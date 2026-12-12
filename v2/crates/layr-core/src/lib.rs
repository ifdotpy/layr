pub mod config;
pub mod conflict;
pub mod db;
pub mod git;
pub mod history;
pub mod layer;
pub mod model;
pub mod repo;
pub mod revset;

pub use config::{
    AuthorConfig, CacheDecl, CacheSyncPolicy, CheckDecl, GlobalConfig, LayerDecl, LocalPeerConfig, ProtectDecl,
    RemotePolicyConfig, RepoConfig, SyncMode, layr_home, verify_peer_signature,
};
pub use conflict::{
    contains_conflict_markers, extract_conflict_hunks, merge_3way, unified_diff, MergeOutcome,
};
pub use db::ProjectDb;
pub use git::{
    collect_commit_history, collect_snapshot_objects, git_fetch_public, git_ls_remote_oid,
    git_push_public, git_push_public_replace, git_push_public_with_lease, import_git_dir_objects, import_git_objects_batch,
    sync_line_dot_git, sync_line_dot_git_with_alternates,
};
pub use history::{normalize_repo_path, RawFileAtRev};
pub use layer::{unlock_peer_layers, LayerRouter};
pub use model::*;
pub use repo::{short_oid, FlatFile, PreparedMerge, Repo};
pub use revset::{eval_revset, RevsetContext};

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::Path;
    use std::process::Command;

    fn tmp_home(name: &str) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!("layr2-core-{}-{}-{}", name, std::process::id(), rand::random::<u32>()));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn stacked_layers_zero_leak_and_commit_message_guard_and_real_git_push() {
        let home = tmp_home("layers-git");
        let repo = Repo::init(&home, "demo").unwrap();
        repo.create_private_layer("private", vec![".env*".to_string(), "secrets/**".to_string()]).unwrap();

        let main_dir = std::path::PathBuf::from(repo.get_line("main").unwrap().unwrap().path);
        fs::write(main_dir.join("hello.txt"), "hello public\n").unwrap();
        fs::write(main_dir.join(".env.prod"), "SECRET_TOKEN=super_secret_999\n").unwrap();

        // Commit-message leak guard MUST refuse mixing public + private under one `-m`!
        let mixed_err = repo.commit("main", CommitOptions { message: "rotate secret and say hi".into(), ..Default::default() });
        assert!(mixed_err.is_err(), "mixed public+private commit must be refused by default");

        // Commit public layer separately
        let pub_commits = repo
            .commit("main", CommitOptions { message: "add hello".into(), layer: Some("main".into()), ..Default::default() })
            .unwrap();
        assert_eq!(pub_commits.len(), 1);
        assert_eq!(pub_commits[0].oid.len(), 40); // Canonical Git SHA-1!

        // Commit private layer separately -> main OID MUST NOT MOVE!
        let priv_commits = repo
            .commit(
                "main",
                CommitOptions { message: "add prod secret".into(), layer: Some("private".into()), ..Default::default() },
            )
            .unwrap();
        assert_eq!(priv_commits.len(), 1);
        assert_eq!(priv_commits[0].on_base.unwrap().to_hex(), pub_commits[0].oid);
        assert_eq!(repo.get_ref("main", "refs/heads/main").unwrap().unwrap().target_oid, pub_commits[0].oid);

        // Push to a real bare Git repository and verify 100% SHA parity & ZERO private leakage!
        let bare = tmp_home("bare-git");
        assert!(Command::new("git").args(["init", "--bare", bare.to_str().unwrap()]).status().unwrap().success());
        let pushed_oid = repo.push_to_git_remote(bare.to_str().unwrap(), "main").unwrap();
        assert_eq!(pushed_oid.to_hex(), pub_commits[0].oid);

        let ls_tree = Command::new("git")
            .arg("--git-dir")
            .arg(&bare)
            .args(["ls-tree", "-r", "--name-only", "refs/heads/main"])
            .output()
            .unwrap();
        assert!(ls_tree.status.success());
        let tree_files = String::from_utf8_lossy(&ls_tree.stdout);
        assert!(tree_files.contains("hello.txt"));
        assert!(!tree_files.contains(".env.prod"), "private file leaked to Git!");

        // Verify real `git log` inside the Layr line works directly!
        let git_log = Command::new("git")
            .current_dir(&main_dir)
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap();
        assert!(git_log.status.success());
        assert_eq!(String::from_utf8_lossy(&git_log.stdout).trim(), pub_commits[0].oid);

        let _ = fs::remove_dir_all(&home);
        let _ = fs::remove_dir_all(&bare);
    }

    #[test]
    fn first_class_conflicts_protected_ref_and_undo_and_line_fork_and_overlap() {
        let home = tmp_home("conflicts-undo");
        let repo = Repo::init(&home, "app").unwrap();
        let main_dir = std::path::PathBuf::from(repo.get_line("main").unwrap().unwrap().path);
        fs::write(main_dir.join("code.rs"), "line1\nshared\nline3\n").unwrap();
        let base = repo.commit("main", CommitOptions { message: "base".into(), ..Default::default() }).unwrap();

        // Protect main
        repo.protect_ref("refs/heads/main", vec!["fast".into()], false).unwrap();

        // Create two lines from base
        let l1 = repo.line_new("agent-1", Some(&base[0].oid), None).unwrap();
        let l2 = repo.line_new("agent-2", Some(&base[0].oid), None).unwrap();

        // Live O(dirty) overlap radar test
        fs::write(Path::new(&l1.path).join("code.rs"), "line1\nfrom-agent-1\nline3\n").unwrap();
        fs::write(Path::new(&l2.path).join("code.rs"), "line1\nfrom-agent-2\nline3\n").unwrap();
        let _ = repo.status("agent-1").unwrap();
        let st2 = repo.status("agent-2").unwrap();
        assert_eq!(st2.overlaps.get("code.rs").unwrap(), &vec!["agent-1".to_string()]);

        // Instant CoW line fork preserves dirty edits!
        let forked = repo.line_fork("agent-1", "agent-1-hyp-b").unwrap();
        assert_eq!(
            fs::read_to_string(Path::new(&forked.path).join("code.rs")).unwrap(),
            "line1\nfrom-agent-1\nline3\n"
        );

        // Commit both sides and merge agent-2 into agent-1 -> first-class conflict in commit!
        repo.commit("agent-1", CommitOptions { message: "a1".into(), ..Default::default() }).unwrap();
        let c2 = repo.commit("agent-2", CommitOptions { message: "a2".into(), ..Default::default() }).unwrap();
        let m = repo.merge("agent-1", &c2[0].oid).unwrap();
        assert!(m.has_conflicts);
        assert_eq!(m.conflicted_paths, vec!["code.rs".to_string()]);

        // Revset conflicts() finds the conflicted commit!
        let confs = repo.eval_revset(Some("agent-1"), "main", "conflicts()").unwrap();
        assert!(confs.contains(&m.commit_oid));

        // Protected main refuses conflicted commit!
        assert!(repo.ensure_ref_admits_commit("refs/heads/main", &m.commit_oid).is_err());

        // Atomic undo reverses the merge cleanly!
        let undone = repo.undo().unwrap();
        assert_eq!(undone.kind, "merge");
        let after_undo_head = repo.get_line("agent-1").unwrap().unwrap().layer_heads["main"].clone();
        assert_ne!(after_undo_head, m.commit_oid);

        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn batched_git_import_snapshot_history_alternates_and_repo_config() {
        use layr_objects::{GitObjKind, GitOid};

        let home = tmp_home("batch-git-home");
        let src = tmp_home("batch-git-src");
        let run_git = |dir: &Path, args: &[&str]| -> String {
            let out = Command::new("git")
                .current_dir(dir)
                .env("GIT_AUTHOR_NAME", "Tester")
                .env("GIT_AUTHOR_EMAIL", "tester@example.com")
                .env("GIT_COMMITTER_NAME", "Tester")
                .env("GIT_COMMITTER_EMAIL", "tester@example.com")
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };

        // Build a real 3-commit Git repo where commit 1 has a blob deleted in commit 2,
        // and commit 3 has a nested dir + a 160000 submodule entry.
        run_git(&src, &["init", "-b", "main"]);
        fs::write(src.join("old_only.txt"), "only in commit 1\n").unwrap();
        run_git(&src, &["add", "old_only.txt"]);
        run_git(&src, &["commit", "-m", "commit 1"]);
        let c1 = GitOid::from_hex(&run_git(&src, &["rev-parse", "HEAD"])).unwrap();
        let old_blob = GitOid::from_hex(&run_git(&src, &["rev-parse", "HEAD:old_only.txt"])).unwrap();

        fs::remove_file(src.join("old_only.txt")).unwrap();
        fs::create_dir_all(src.join("nested/sub")).unwrap();
        fs::write(src.join("nested/sub/hello.txt"), "hello v2\n").unwrap();
        run_git(&src, &["add", "-A"]);
        run_git(&src, &["commit", "-m", "commit 2"]);
        let c2 = GitOid::from_hex(&run_git(&src, &["rev-parse", "HEAD"])).unwrap();

        // Add a 160000 gitlink entry (submodule) pointing to a fake commit SHA that doesn't exist locally.
        let fake_submod = "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef";
        let fake_submod_oid = GitOid::from_hex(fake_submod).unwrap();
        run_git(
            &src,
            &["update-index", "--add", "--cacheinfo", &format!("160000,{fake_submod},ext/submod")],
        );
        fs::write(src.join("root.txt"), "root file\n").unwrap();
        run_git(&src, &["add", "root.txt"]);
        run_git(&src, &["commit", "-m", "commit 3"]);
        let c3 = GitOid::from_hex(&run_git(&src, &["rev-parse", "HEAD"])).unwrap();
        let root_blob = GitOid::from_hex(&run_git(&src, &["rev-parse", "HEAD:root.txt"])).unwrap();
        let nested_blob =
            GitOid::from_hex(&run_git(&src, &["rev-parse", "HEAD:nested/sub/hello.txt"])).unwrap();

        // Repack the source repo so all objects live in a packfile.
        run_git(&src, &["repack", "-ad"]);
        let src_git_dir = src.join(".git");

        let repo = Repo::init(&home, "demo").unwrap();

        // 1. collect_snapshot_objects captures c3 + trees + current blobs, skipping old_only.txt and 160000 submod!
        let snap = collect_snapshot_objects(&src_git_dir, &c3.to_hex()).unwrap();
        assert!(snap.contains(&c3));
        assert!(snap.contains(&root_blob));
        assert!(snap.contains(&nested_blob));
        assert!(!snap.contains(&old_blob), "snapshot must not include blobs from older commits");
        assert!(!snap.contains(&fake_submod_oid), "snapshot must skip 160000 submodule entries");

        // 2. import_git_objects_batch imports snapshot + gracefully ignores missing OIDs and duplicates!
        let mut batch_req = snap.clone();
        batch_req.push(c3); // duplicate
        batch_req.push(fake_submod_oid); // missing in git_dir
        let imported = import_git_objects_batch(&src_git_dir, &repo.pool, &batch_req).unwrap();
        assert_eq!(imported.len(), snap.len());
        for oid in &snap {
            assert!(repo.pool.has_git(oid));
        }
        assert!(!repo.pool.has_git(&fake_submod_oid));
        // Second call skips all already-imported objects.
        let imported_again = import_git_objects_batch(&src_git_dir, &repo.pool, &snap).unwrap();
        assert!(imported_again.is_empty());

        // 3. collect_commit_history respects max_commits and returns commits only.
        let hist_2 = collect_commit_history(&src_git_dir, &[c3.to_hex()], 2).unwrap();
        assert_eq!(hist_2, vec![c3, c2]);
        let hist_all = collect_commit_history(&src_git_dir, &[c3.to_hex()], 10).unwrap();
        assert_eq!(hist_all, vec![c3, c2, c1]);

        let hist_imported = import_git_objects_batch(&src_git_dir, &repo.pool, &hist_all).unwrap();
        assert_eq!(hist_imported, vec![c2, c1]); // c3 was already imported
        for oid in &hist_all {
            let (kind, _) = repo.pool.get_git_object(oid).unwrap();
            assert_eq!(kind, GitObjKind::Commit);
        }

        // Batched SQLite commit indexing in a single transaction.
        let indexed = repo.index_git_commits(&hist_all).unwrap();
        assert_eq!(indexed, 3);
        let indexed_again = repo.index_git_commits(&hist_all).unwrap();
        assert_eq!(indexed_again, 0);
        assert_eq!(repo.get_commit(&c1.to_hex()).unwrap().unwrap().message.trim(), "commit 1");
        assert_eq!(repo.get_commit(&c3.to_hex()).unwrap().unwrap().message.trim(), "commit 3");

        // 4. git_packs_dir alternates: copy pack/ into repo.git_packs_dir() and verify `refresh_line_git`
        // exposes historical blobs (like old_blob) to `git` without duplicating them into `pool`!
        assert!(!repo.pool.has_git(&old_blob));
        let packs_dest = repo.git_packs_dir().join("pack");
        fs::create_dir_all(&packs_dest).unwrap();
        for entry in fs::read_dir(src_git_dir.join("objects/pack")).unwrap() {
            let entry = entry.unwrap();
            fs::copy(entry.path(), packs_dest.join(entry.file_name())).unwrap();
        }
        repo.refresh_line_git("main").unwrap();

        let main_dir = std::path::PathBuf::from(repo.get_line("main").unwrap().unwrap().path);
        let alts = fs::read_to_string(main_dir.join(".git/objects/info/alternates")).unwrap();
        let alt_lines: Vec<&str> = alts.lines().collect();
        assert_eq!(alt_lines.len(), 2);
        assert_eq!(alt_lines[0], repo.pool.git_objects_dir().to_string_lossy());
        assert_eq!(alt_lines[1], repo.git_packs_dir().to_string_lossy());

        // Real `git cat-file -p` inside the line reads `old_blob` straight from `git-packs/`!
        let old_content = run_git(&main_dir, &["cat-file", "-p", &old_blob.to_hex()]);
        assert_eq!(old_content, "only in commit 1");

        // 5. save_repo_config and load_repo_config agree atomically.
        let mut rcfg = RepoConfig::default();
        rcfg.checks.insert(
            "fast".to_string(),
            CheckDecl { command: "cargo test".to_string(), save_caches: true, peer: None, inputs: Vec::new() },
        );
        rcfg.caches.insert(
            "cargo-target".to_string(),
            CacheDecl {
                path: "target".to_string(),
                adapter: "cargo".to_string(),
                history: 3,
                limit_gb: 20,
            },
        );
        repo.save_repo_config(&rcfg).unwrap();
        assert!(repo.project_dir.join("layr.toml").is_file());
        let loaded = repo.load_repo_config().unwrap();
        assert_eq!(loaded.checks, rcfg.checks);
        assert_eq!(loaded.caches, rcfg.caches);

        let _ = fs::remove_dir_all(&home);
        let _ = fs::remove_dir_all(&src);
    }

    #[test]
    fn tracked_files_matching_gitignore_stay_in_status_and_commits() {
        let home = tmp_home("tracked-ignored");
        let repo = Repo::init(&home, "app").unwrap();
        let main_dir = std::path::PathBuf::from(repo.get_line("main").unwrap().unwrap().path);

        // Commit files first, then add a .gitignore that matches some of them. Git keeps
        // tracking such files; only untracked matches are ignored.
        fs::create_dir_all(main_dir.join("artifacts/run")).unwrap();
        fs::create_dir_all(main_dir.join("api/[project]")).unwrap();
        fs::write(main_dir.join("artifacts/run/L1.png"), b"png").unwrap();
        fs::write(main_dir.join("api/[project]/route.ts"), "route\n").unwrap();
        fs::write(main_dir.join("probe.dxf"), "dxf\n").unwrap();
        fs::write(main_dir.join("a.txt"), "a0\n").unwrap();
        repo.commit("main", CommitOptions { message: "files".into(), ..Default::default() }).unwrap();
        fs::write(main_dir.join(".gitignore"), "artifacts/\n*.dxf\napi/\n").unwrap();
        repo.commit("main", CommitOptions { message: "ignore".into(), ..Default::default() }).unwrap();

        // An untracked file that matches .gitignore stays ignored.
        fs::write(main_dir.join("artifacts/run/new.png"), b"new").unwrap();
        fs::write(main_dir.join("other.dxf"), "dxf\n").unwrap();

        let status = repo.status("main").unwrap();
        let changed: Vec<String> = status.changes_by_layer.values().flatten().map(|c| c.path.clone()).collect();
        assert!(changed.is_empty(), "tracked ignored files must not show as changed: {changed:?}");

        // A commit of an unrelated edit keeps the tracked ignored files in the tree.
        fs::write(main_dir.join("a.txt"), "a1\n").unwrap();
        let c = repo.commit("main", CommitOptions { message: "edit".into(), ..Default::default() }).unwrap()[0].clone();
        let files = repo.read_commit_files(&c).unwrap();
        for p in ["artifacts/run/L1.png", "api/[project]/route.ts", "probe.dxf"] {
            assert!(files.contains_key(p), "commit dropped tracked file {p}");
        }
        for p in ["artifacts/run/new.png", "other.dxf"] {
            assert!(!files.contains_key(p), "commit added ignored untracked file {p}");
        }

        // An edit to a tracked ignored file is a change, as in Git.
        fs::write(main_dir.join("probe.dxf"), "dxf2\n").unwrap();
        let status = repo.status("main").unwrap();
        let changed: Vec<String> = status.changes_by_layer.values().flatten().map(|c| c.path.clone()).collect();
        assert_eq!(changed, vec!["probe.dxf".to_string()]);

        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn regression_attar_164_merge_fetch_rebase_status_line_new() {
        let home = tmp_home("attar-164");
        let bare = tmp_home("attar-164-bare");
        assert!(Command::new("git").args(["init", "--bare", bare.to_str().unwrap()]).status().unwrap().success());

        let repo = Repo::init(&home, "app").unwrap();
        let main_dir = std::path::PathBuf::from(repo.get_line("main").unwrap().unwrap().path);

        // Setup .gitignore so build outputs are ignored.
        fs::write(main_dir.join(".gitignore"), "out/\n*.o\n").unwrap();
        fs::write(main_dir.join("a.txt"), "m0\n").unwrap();
        let m0 = repo.commit("main", CommitOptions { message: "M0".into(), ..Default::default() }).unwrap()[0].clone();

        // Push M0 to bare git remote.
        repo.push_to_git_remote(bare.to_str().unwrap(), "main").unwrap();

        // Advance main to M1 and M2 locally (ahead of remote!).
        fs::write(main_dir.join("a.txt"), "m1\n").unwrap();
        let m1 = repo.commit("main", CommitOptions { message: "M1".into(), ..Default::default() }).unwrap()[0].clone();
        fs::write(main_dir.join("b.txt"), "m2\n").unwrap();
        let m2 = repo.commit("main", CommitOptions { message: "M2".into(), ..Default::default() }).unwrap()[0].clone();

        // Defect #3: fetch from git remote MUST NOT rewind local refs/heads/main when local is ahead!
        let fetched_tip = repo
            .fetch_from_git_remote_named(Some("github"), bare.to_str().unwrap(), "main")
            .unwrap();
        assert_eq!(fetched_tip.to_hex(), m0.oid);
        assert_eq!(
            repo.get_ref("main", "refs/heads/main").unwrap().unwrap().target_oid,
            m2.oid,
            "fetch MUST NOT rewind local refs/heads/main"
        );
        assert_eq!(
            repo.get_ref("main", "refs/remotes/github/main").unwrap().unwrap().target_oid,
            m0.oid,
            "fetch MUST record remote tracking ref"
        );

        // Defect #7: line_new --from <unknown OID> MUST fail and leave no directory behind!
        assert!(repo.line_new("ghost", Some("deadbeef1234567890"), None).is_err());
        assert!(repo.get_line("ghost").unwrap().is_none());
        assert!(!repo.project_dir.join("lines/ghost").exists());

        // Defect #1: merge MUST refuse dirty edits/untracked files AND preserve ignored build outputs!
        let feat = repo.line_new("feat", Some(&m1.oid), None).unwrap();
        let feat_dir = std::path::PathBuf::from(&feat.path);
        fs::create_dir_all(feat_dir.join("out")).unwrap();
        fs::write(feat_dir.join("out/artifact.o"), b"keep-build-output").unwrap();

        // Uncommitted edit in feat -> fast-forward merge MUST fail and preserve edit!
        fs::write(feat_dir.join("a.txt"), "dirty-uncommitted\n").unwrap();
        assert!(repo.merge("feat", &m2.oid).is_err());
        assert_eq!(fs::read_to_string(feat_dir.join("a.txt")).unwrap(), "dirty-uncommitted\n");
        assert_eq!(fs::read(feat_dir.join("out/artifact.o")).unwrap(), b"keep-build-output");

        // Untracked non-ignored file -> merge MUST fail and preserve untracked file!
        fs::write(feat_dir.join("a.txt"), "m1\n").unwrap();
        fs::write(feat_dir.join("scratch.txt"), "do-not-delete\n").unwrap();
        assert!(repo.merge("feat", &m2.oid).is_err());
        assert_eq!(fs::read_to_string(feat_dir.join("scratch.txt")).unwrap(), "do-not-delete\n");

        // Clean working copy + ignored build output -> FF merge succeeds AND preserves ignored build output!
        fs::remove_file(feat_dir.join("scratch.txt")).unwrap();
        let ff = repo.merge("feat", &m2.oid).unwrap();
        assert_eq!(ff.commit_oid, m2.oid);
        assert_eq!(fs::read_to_string(feat_dir.join("b.txt")).unwrap(), "m2\n");
        assert_eq!(
            fs::read(feat_dir.join("out/artifact.o")).unwrap(),
            b"keep-build-output",
            "ignored build output MUST survive fast-forward merge"
        );

        // Defect #6: Rebase of a line that merged main MUST NOT walk to root AND MUST preserve original author!
        let dev = repo.line_new("dev", Some(&m1.oid), None).unwrap();
        let dev_dir = std::path::PathBuf::from(&dev.path);
        // Create F1 authored by Alice
        let mut f1_files = repo.read_commit_files(&repo.get_commit(&m1.oid).unwrap().unwrap()).unwrap();
        f1_files.insert(
            "alice.txt".to_string(),
            FlatFile { mode: 0o644, bytes: b"from-alice\n".to_vec(), symlink: false, mtime: now_unix() },
        );
        let f1 = repo
            .create_main_commit(
                &f1_files,
                vec![layr_objects::GitOid::from_hex(&m1.oid).unwrap()],
                "F1 by Alice",
                "Alice Dev",
                "alice@example.com",
                None,
                None,
            )
            .unwrap();
        // Advance dev line to F1 cleanly
        let mut dev_rec = repo.get_line("dev").unwrap().unwrap();
        let dev_old = dev_rec.layer_heads.clone();
        dev_rec.layer_heads.insert("main".into(), f1.oid.clone());
        repo.sync_line_workspace_from_trees(&dev_rec, &dev_old).unwrap();
        repo.db.write(|tx| {
            tx.execute(
                "UPDATE lines SET layer_heads_json = ?1 WHERE name = 'dev'",
                rusqlite::params![serde_json::to_string(&dev_rec.layer_heads)?],
            )?;
            Ok(())
        }).unwrap();
        // Merge M2 into dev -> creates merge commit F2 with parents [F1, M2]
        let f2 = repo.merge("dev", &m2.oid).unwrap();
        assert!(!f2.has_conflicts);
        // Add F3 on top of F2 authored by Bob
        let mut f3_files = repo.read_commit_files(&repo.get_commit(&f2.commit_oid).unwrap().unwrap()).unwrap();
        f3_files.insert(
            "bob.txt".to_string(),
            FlatFile { mode: 0o644, bytes: b"from-bob\n".to_vec(), symlink: false, mtime: now_unix() },
        );
        let f3 = repo
            .create_main_commit(
                &f3_files,
                vec![layr_objects::GitOid::from_hex(&f2.commit_oid).unwrap()],
                "F3 by Bob",
                "Bob Dev",
                "bob@example.com",
                None,
                None,
            )
            .unwrap();
        let mut dev_rec = repo.get_line("dev").unwrap().unwrap();
        let dev_old = dev_rec.layer_heads.clone();
        dev_rec.layer_heads.insert("main".into(), f3.oid.clone());
        repo.sync_line_workspace_from_trees(&dev_rec, &dev_old).unwrap();
        repo.db.write(|tx| {
            tx.execute(
                "UPDATE lines SET layer_heads_json = ?1 WHERE name = 'dev'",
                rusqlite::params![serde_json::to_string(&dev_rec.layer_heads)?],
            )?;
            Ok(())
        }).unwrap();
        // Advance main to M3
        fs::write(main_dir.join("c.txt"), "m3\n").unwrap();
        let m3 = repo.commit("main", CommitOptions { message: "M3".into(), ..Default::default() }).unwrap()[0].clone();

        // Rebase dev onto M3: MUST replay ONLY F1 and F3 (2 commits), preserving Alice & Bob as authors!
        let rb = repo.rebase("dev", &m3.oid).unwrap();
        assert!(!rb.has_conflicts);
        let top = repo.get_commit(&rb.commit_oid).unwrap().unwrap();
        assert_eq!(top.message.trim(), "F3 by Bob");
        assert_eq!(top.author, "Bob Dev <bob@example.com>");
        let prev = repo.get_commit(&top.parents[0]).unwrap().unwrap();
        assert_eq!(prev.message.trim(), "F1 by Alice");
        assert_eq!(prev.author, "Alice Dev <alice@example.com>");
        assert_eq!(
            prev.parents,
            vec![m3.oid.clone()],
            "rebase MUST stop at M3 and NOT replay M0/M1 to root!"
        );
        assert_eq!(fs::read_to_string(dev_dir.join("alice.txt")).unwrap(), "from-alice\n");
        assert_eq!(fs::read_to_string(dev_dir.join("bob.txt")).unwrap(), "from-bob\n");
        assert_eq!(fs::read_to_string(dev_dir.join("c.txt")).unwrap(), "m3\n");

        // Conflicted HEAD immediately after merge MUST report Conflicted in status (without editing file)!
        let c_a = repo.line_new("conf-a", Some(&m3.oid), None).unwrap();
        let c_b = repo.line_new("conf-b", Some(&m3.oid), None).unwrap();
        fs::write(Path::new(&c_a.path).join("a.txt"), "side-a\n").unwrap();
        repo.commit("conf-a", CommitOptions { message: "side-a".into(), ..Default::default() }).unwrap();
        fs::write(Path::new(&c_b.path).join("a.txt"), "side-b\n").unwrap();
        let cb = repo.commit("conf-b", CommitOptions { message: "side-b".into(), ..Default::default() }).unwrap();
        let cm = repo.merge("conf-a", &cb[0].oid).unwrap();
        assert!(cm.has_conflicts);
        let st_after_merge = repo.status("conf-a").unwrap();
        let main_changes = st_after_merge.changes_by_layer.get("main").expect("conflicted head must show in status");
        assert!(
            main_changes.iter().any(|f| f.path == "a.txt" && f.kind == FileChangeKind::Conflicted),
            "expected a.txt Conflicted right after merge, got {main_changes:?}"
        );

        let _ = fs::remove_dir_all(&home);
        let _ = fs::remove_dir_all(&bare);
    }

    #[test]
    fn cas_finalization_and_barrier_synchronized_git_lease_race() {
        let home = tmp_home("cas-final-race");
        let bare = tmp_home("cas-final-bare");
        assert!(Command::new("git")
            .args(["init", "--bare", bare.to_str().unwrap()])
            .status()
            .unwrap()
            .success());

        let repo = Repo::init(&home, "demo").unwrap();
        let main_dir = std::path::PathBuf::from(repo.get_line("main").unwrap().unwrap().path);
        fs::write(main_dir.join("a.txt"), "base\n").unwrap();
        let base_c = repo
            .commit("main", CommitOptions { message: "base".into(), ..Default::default() })
            .unwrap()[0]
            .clone();
        let base_oid = layr_objects::GitOid::from_hex(&base_c.oid).unwrap();
        git_push_public(&repo.pool, bare.to_str().unwrap(), &base_oid, "refs/heads/main").unwrap();

        // 1. Barrier-synchronized server-side `--force-with-lease` race:
        //    Both threads pass the `ls-remote` pre-check seeing `base_oid`, synchronize on a
        //    Barrier AFTER pre-check, then race `git push --force-with-lease=refs/heads/main:B`.
        //    Exactly ONE wins, and the loser MUST be rejected by `receive-pack` ("lease rejected").
        let l1 = repo.line_new("racer1", Some(&base_c.oid), None).unwrap();
        let l2 = repo.line_new("racer2", Some(&base_c.oid), None).unwrap();
        fs::write(Path::new(&l1.path).join("r1.txt"), "one\n").unwrap();
        let c1 = repo
            .commit("racer1", CommitOptions { message: "r1".into(), ..Default::default() })
            .unwrap()[0]
            .clone();
        fs::write(Path::new(&l2.path).join("r2.txt"), "two\n").unwrap();
        let c2 = repo
            .commit("racer2", CommitOptions { message: "r2".into(), ..Default::default() })
            .unwrap()[0]
            .clone();
        let oid1 = layr_objects::GitOid::from_hex(&c1.oid).unwrap();
        let oid2 = layr_objects::GitOid::from_hex(&c2.oid).unwrap();

        let barrier = std::sync::Barrier::new(2);
        let bare_url = bare.to_str().unwrap();
        let (r1, r2) = std::thread::scope(|s| {
            let h1 = s.spawn(|| {
                git::git_push_public_with_lease_impl(
                    &repo.pool,
                    bare_url,
                    &oid1,
                    "refs/heads/main",
                    Some(&base_oid),
                    Some(&barrier),
                )
            });
            let h2 = s.spawn(|| {
                git::git_push_public_with_lease_impl(
                    &repo.pool,
                    bare_url,
                    &oid2,
                    "refs/heads/main",
                    Some(&base_oid),
                    Some(&barrier),
                )
            });
            (h1.join().unwrap(), h2.join().unwrap())
        });
        assert_eq!(
            (r1.is_ok() as u8) + (r2.is_ok() as u8),
            1,
            "exactly one barrier-synchronized leased push must win: r1={r1:?} r2={r2:?}"
        );
        let loser_err = match (&r1, &r2) {
            (Err(e), Ok(())) | (Ok(()), Err(e)) => e.to_string(),
            _ => unreachable!(),
        };
        assert!(
            loser_err.contains("git push lease rejected"),
            "loser must be rejected by server-side receive-pack lease (not precheck), got: {loser_err}"
        );

        // 2. Concurrent finalization-level SQLite CAS race (`update_line_main_head_cas` directly):
        //    Two threads synchronize on a Barrier and race `update_line_main_head_cas` from
        //    `base_c.oid` to distinct commits `c1.oid` and `c2.oid`. Exactly ONE wins inside the
        //    SQLite IMMEDIATE transaction, and the loser fails with expected & actual OIDs!
        let base_heads = repo.get_line("main").unwrap().unwrap().layer_heads;
        let mut line_for_c1 = repo.get_line("main").unwrap().unwrap();
        line_for_c1.layer_heads.insert("main".into(), c1.oid.clone());
        let mut line_for_c2 = repo.get_line("main").unwrap().unwrap();
        line_for_c2.layer_heads.insert("main".into(), c2.oid.clone());
        let cas_barrier = std::sync::Barrier::new(2);
        let (cas1, cas2) = std::thread::scope(|s| {
            let h1 = s.spawn(|| {
                cas_barrier.wait();
                repo.update_line_main_head_cas(
                    &line_for_c1,
                    &base_heads,
                    &base_c.oid,
                    Some(&base_c.oid),
                    &c1.oid,
                )
            });
            let h2 = s.spawn(|| {
                cas_barrier.wait();
                repo.update_line_main_head_cas(
                    &line_for_c2,
                    &base_heads,
                    &base_c.oid,
                    Some(&base_c.oid),
                    &c2.oid,
                )
            });
            (h1.join().unwrap(), h2.join().unwrap())
        });
        assert_eq!(
            (cas1.is_ok() as u8) + (cas2.is_ok() as u8),
            1,
            "exactly one concurrent SQLite CAS must win: cas1={cas1:?} cas2={cas2:?}"
        );
        let (winner_oid, cas_loser_err) = match (&cas1, &cas2) {
            (Ok(()), Err(e)) => (c1.oid.as_str(), e.to_string()),
            (Err(e), Ok(())) => (c2.oid.as_str(), e.to_string()),
            _ => unreachable!(),
        };
        assert!(
            cas_loser_err.contains(&base_c.oid) && cas_loser_err.contains(winner_oid),
            "expected expected/actual OIDs in concurrent CAS error, got: {cas_loser_err}"
        );
        assert_eq!(
            repo.get_ref("main", "refs/heads/main").unwrap().unwrap().target_oid,
            winner_oid,
            "refs/heads/main must match the CAS winner"
        );
        assert_eq!(
            repo.get_line("main").unwrap().unwrap().layer_heads.get("main").map(String::as_str),
            Some(winner_oid),
            "main line head in DB must match the CAS winner"
        );

        // Restore main line + ref back to base_c.oid cleanly, then test same-OID retry after
        // failed `read-tree --reset` (checking exit status of every Git command!).
        let winner_heads = repo.get_line("main").unwrap().unwrap().layer_heads;
        let mut restore_line = repo.get_line("main").unwrap().unwrap();
        restore_line.layer_heads.insert("main".into(), base_c.oid.clone());
        repo.update_line_main_head_cas(
            &restore_line,
            &winner_heads,
            winner_oid,
            Some(winner_oid),
            &base_c.oid,
        )
        .unwrap();
        repo.clear_workspace_sync_pending("main", &restore_line.layer_heads)
            .unwrap();
        repo.refresh_line_git("main").unwrap();
        fs::write(main_dir.join(".git/index.lock"), "locked").unwrap();
        fs::write(main_dir.join("a.txt"), "v2-retry\n").unwrap();
        let commit_err = repo
            .commit("main", CommitOptions { message: "v2 blocked".into(), ..Default::default() })
            .expect_err("commit must fail closed while .git/index.lock blocks read-tree");
        assert!(commit_err.to_string().contains("read-tree"));
        // Remove the lock and retry `refresh_line_git("main")` on the SAME new OID:
        // because neither `refs/heads/main` nor `layr-index-synced` was written before
        // `read-tree` + `update-index` succeeded, the retry MUST re-run index sync!
        fs::remove_file(main_dir.join(".git/index.lock")).unwrap();
        repo.refresh_line_git("main").unwrap();
        let head_after = Command::new("git")
            .current_dir(&main_dir)
            .args(["rev-parse", "HEAD^{tree}"])
            .output()
            .unwrap();
        assert!(
            head_after.status.success(),
            "git rev-parse HEAD^{{tree}} failed: {}",
            String::from_utf8_lossy(&head_after.stderr)
        );
        let wt_after = Command::new("git")
            .current_dir(&main_dir)
            .args(["write-tree"])
            .output()
            .unwrap();
        assert!(
            wt_after.status.success(),
            "git write-tree failed: {}",
            String::from_utf8_lossy(&wt_after.stderr)
        );
        let head_tree = String::from_utf8_lossy(&head_after.stdout).trim().to_string();
        let write_tree = String::from_utf8_lossy(&wt_after.stdout).trim().to_string();
        assert_eq!(head_tree.len(), 40);
        assert_eq!(
            write_tree, head_tree,
            "same-OID retry after failed read-tree MUST repair .git/index to match HEAD^{{tree}}"
        );
        let st_after = Command::new("git")
            .current_dir(&main_dir)
            .args(["status", "--porcelain"])
            .output()
            .unwrap();
        assert!(
            st_after.status.success(),
            "git status --porcelain failed: {}",
            String::from_utf8_lossy(&st_after.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&st_after.stdout).trim(),
            "",
            "git status must be clean after same-OID refresh retry"
        );

        let _ = fs::remove_dir_all(&home);
        let _ = fs::remove_dir_all(&bare);
    }

    #[test]
    fn upgrade_staged_preserve_refresh_failure_same_candidate_lease_and_workspace_repair() {
        let home = tmp_home("v2018-regressions");
        let bare = tmp_home("v2018-bare");
        assert!(Command::new("git")
            .args(["init", "--bare", bare.to_str().unwrap()])
            .status()
            .unwrap()
            .success());

        let repo = Repo::init(&home, "demo").unwrap();
        let main_dir = std::path::PathBuf::from(repo.get_line("main").unwrap().unwrap().path);
        fs::write(main_dir.join("a.txt"), "base\n").unwrap();
        let base_c = repo
            .commit("main", CommitOptions { message: "base".into(), ..Default::default() })
            .unwrap()[0]
            .clone();
        let base_oid = layr_objects::GitOid::from_hex(&base_c.oid).unwrap();

        // 1. Upgrade staged-change preservation: simulate upgrading from <= v2.0.16 where
        //    `.git/layr-index-synced` does not exist yet while the user has a staged file.
        let _ = fs::remove_file(main_dir.join(".git/layr-index-synced"));
        fs::write(main_dir.join("staged.txt"), "keep-me-staged\n").unwrap();
        assert!(Command::new("git")
            .current_dir(&main_dir)
            .args(["add", "staged.txt"])
            .status()
            .unwrap()
            .success());
        repo.refresh_line_git("main").unwrap();
        let cached = Command::new("git")
            .current_dir(&main_dir)
            .args(["diff", "--cached", "--name-only"])
            .output()
            .unwrap();
        assert!(cached.status.success());
        assert_eq!(
            String::from_utf8_lossy(&cached.stdout).trim(),
            "staged.txt",
            "first refresh after upgrade MUST NOT discard staged index changes at unchanged HEAD!"
        );
        // Clean up staged file for remaining assertions.
        assert!(Command::new("git")
            .current_dir(&main_dir)
            .args(["rm", "-f", "staged.txt"])
            .status()
            .unwrap()
            .success());

        // 2. Direct `update-index --refresh` failure branch (AFTER `read-tree --reset` succeeds!):
        //    Remove `.git/index` and `.git/layr-index-synced`, pass a non-existent work-tree dir
        //    so `read-tree --reset` recreates `.git/index` and then `update-index --refresh` fails.
        let dot_git = main_dir.join(".git");
        let _ = fs::remove_file(dot_git.join("index"));
        let _ = fs::remove_file(dot_git.join("layr-index-synced"));
        let missing_wt = home.join("does-not-exist-worktree");
        let refs_map = std::collections::BTreeMap::from([("refs/heads/main".to_string(), base_oid)]);
        let ui_err = sync_line_dot_git_with_alternates(
            &missing_wt,
            &dot_git,
            &repo.pool,
            "main",
            Some(&base_oid),
            &refs_map,
            &[],
        )
        .expect_err("update-index --refresh MUST fail closed on bad work-tree");
        assert!(
            ui_err.to_string().contains("update-index --refresh failed"),
            "expected update-index --refresh error, got: {ui_err}"
        );
        assert!(
            dot_git.join("index").is_file(),
            "read-tree recreated index before refresh failed"
        );
        assert!(
            !dot_git.join("layr-index-synced").is_file(),
            "layr-index-synced must NOT be written when update-index --refresh failed"
        );
        // Retrying on the SAME OID with the real `main_dir` MUST still run refresh & write marker!
        sync_line_dot_git_with_alternates(
            &main_dir,
            &dot_git,
            &repo.pool,
            "main",
            Some(&base_oid),
            &refs_map,
            &[],
        )
        .unwrap();
        assert_eq!(
            fs::read_to_string(dot_git.join("layr-index-synced")).unwrap().trim(),
            base_c.oid
        );

        // 3. Concurrent identical-candidate leased push (`--porcelain` `=` detection):
        //    Two threads both pass pre-check seeing `base_oid`, synchronize on a Barrier, and
        //    push the EXACT SAME candidate `c1` with `--expect base_oid`. Exactly ONE succeeds;
        //    the other fails with "already installed concurrently" (or lease rejected).
        git_push_public(&repo.pool, bare.to_str().unwrap(), &base_oid, "refs/heads/main").unwrap();
        let feat = repo.line_new("feat", Some(&base_c.oid), None).unwrap();
        fs::write(Path::new(&feat.path).join("feat.txt"), "hello\n").unwrap();
        let feat_c = repo
            .commit("feat", CommitOptions { message: "feat".into(), ..Default::default() })
            .unwrap()[0]
            .clone();
        let feat_oid = layr_objects::GitOid::from_hex(&feat_c.oid).unwrap();
        let barrier = std::sync::Barrier::new(2);
        let bare_url = bare.to_str().unwrap();
        let (p1, p2) = std::thread::scope(|s| {
            let h1 = s.spawn(|| {
                git::git_push_public_with_lease_impl(
                    &repo.pool,
                    bare_url,
                    &feat_oid,
                    "refs/heads/main",
                    Some(&base_oid),
                    Some(&barrier),
                )
            });
            let h2 = s.spawn(|| {
                git::git_push_public_with_lease_impl(
                    &repo.pool,
                    bare_url,
                    &feat_oid,
                    "refs/heads/main",
                    Some(&base_oid),
                    Some(&barrier),
                )
            });
            (h1.join().unwrap(), h2.join().unwrap())
        });
        assert_eq!(
            (p1.is_ok() as u8) + (p2.is_ok() as u8),
            1,
            "exactly one concurrent pusher of the SAME candidate must succeed: p1={p1:?} p2={p2:?}"
        );
        let loser = match (&p1, &p2) {
            (Ok(()), Err(e)) | (Err(e), Ok(())) => e.to_string(),
            _ => unreachable!(),
        };
        assert!(
            loser.contains("already installed concurrently") || loser.contains("lease rejected"),
            "expected already-installed or lease-rejected diagnostic, got: {loser}"
        );

        // 4. Won CAS followed by failed `.git` refresh leaves durable pending marker, and the
        //    next `status("main")` automatically repairs the workspace + `.git` and clears it!
        fs::write(main_dir.join(".git/index.lock"), "locked").unwrap();
        let prep = repo
            .prepare_merge_candidate_with_expect("main", &feat_c.oid, Some(&base_c.oid))
            .unwrap();
        let merge_err = repo
            .finish_prepared_merge(prep)
            .expect_err("finish_prepared_merge must fail when .git/index.lock blocks refresh");
        assert!(merge_err.to_string().contains("read-tree"));
        // DB CAS won (head is now feat_c.oid), remove lock and invoke `status` -> auto-repairs!
        fs::remove_file(main_dir.join(".git/index.lock")).unwrap();
        let st = repo.status("main").unwrap();
        assert_eq!(st.layer_heads.get("main").map(String::as_str), Some(feat_c.oid.as_str()));
        assert!(st.changes_by_layer.values().all(|v| v.is_empty()));
        assert_eq!(fs::read_to_string(main_dir.join("feat.txt")).unwrap(), "hello\n");
        let git_st = Command::new("git")
            .current_dir(&main_dir)
            .args(["status", "--porcelain"])
            .output()
            .unwrap();
        assert!(git_st.status.success());
        assert_eq!(String::from_utf8_lossy(&git_st.stdout).trim(), "");

        let _ = fs::remove_dir_all(&home);
        let _ = fs::remove_dir_all(&bare);
    }

    #[test]
    fn asset_layer_encryption_zero_leak_grant_sync_and_line_new_exclusion() {
        let home = tmp_home("asset-layer");
        let bare = tmp_home("asset-bare");
        assert!(Command::new("git")
            .args(["init", "--bare", bare.to_str().unwrap()])
            .status()
            .unwrap()
            .success());

        let repo = Repo::init(&home, "studio").unwrap();
        let asset = repo
            .create_asset_layer("assets", vec!["assets/**".to_string()], Some(25))
            .unwrap();
        assert_eq!(asset.visibility, LayerVisibility::Asset);
        assert_eq!(asset.visibility.as_str(), "asset");
        assert_eq!(LayerVisibility::from_str("asset"), LayerVisibility::Asset);
        assert!(asset.visibility.is_encrypted());
        assert!(!asset.visibility.is_git_backed());
        assert!(asset.key_id.is_some());
        assert_eq!(asset.wrapped_keys.len(), 1);

        // Verify layr.toml persisted visibility = "asset" and max_cache_gb = 25
        let main_dir = std::path::PathBuf::from(repo.get_line("main").unwrap().unwrap().path);
        let rcfg = RepoConfig::load(&main_dir).unwrap();
        let decl = rcfg.layers.get("assets").expect("assets decl in layr.toml");
        assert_eq!(decl.visibility, "asset");
        assert_eq!(decl.max_cache_gb, Some(25));
        assert_eq!(decl.paths, vec!["assets/**".to_string()]);
        assert!(!decl.auto_snap);

        // Grant asset layer to a second peer succeeds (and fails on public layer)
        let peer_b = LocalPeerConfig::generate("peer-b");
        let peer_b_box = peer_b.box_public_bytes().unwrap();
        repo.grant_layer_to_peer("assets", &peer_b.id, &peer_b_box).unwrap();
        let refreshed = repo.get_layer("assets").unwrap().unwrap();
        assert_eq!(refreshed.wrapped_keys.len(), 2);
        let unlocked_b = unlock_peer_layers(&[refreshed], &peer_b).unwrap();
        assert!(unlocked_b.contains_key("assets"), "peer-b must unlock granted asset layer");
        assert!(repo.grant_layer_to_peer("main", &peer_b.id, &peer_b_box).is_err());

        // Write public + asset files and commit separately
        fs::write(main_dir.join("README.md"), "# Studio\n").unwrap();
        fs::create_dir_all(main_dir.join("assets/models")).unwrap();
        fs::write(main_dir.join("assets/models/hero.glb"), b"GLB_BINARY_DATA_1234").unwrap();

        // Leak guard refuses mixed public + asset commit
        assert!(repo
            .commit("main", CommitOptions { message: "mixed".into(), ..Default::default() })
            .is_err());

        let pub_c = repo
            .commit(
                "main",
                CommitOptions { message: "add readme".into(), layer: Some("main".into()), ..Default::default() },
            )
            .unwrap();
        let asset_c = repo
            .commit(
                "main",
                CommitOptions { message: "add hero glb".into(), layer: Some("assets".into()), ..Default::default() },
            )
            .unwrap();
        assert_eq!(asset_c[0].oid.len(), 64); // Encrypted BLAKE3 ObjectId
        assert_eq!(asset_c[0].on_base.unwrap().to_hex(), pub_c[0].oid);
        assert_eq!(repo.get_commit(&asset_c[0].oid).unwrap().unwrap().message, "add hero glb");

        // Strict zero-leak: push_to_git_remote NEVER leaks assets, and push_layer_to_git_remote rejects asset layers
        repo.push_to_git_remote(bare.to_str().unwrap(), "main").unwrap();
        assert!(repo
            .push_layer_to_git_remote("assets", bare.to_str().unwrap(), "main")
            .is_err());
        let ls_tree = Command::new("git")
            .arg("--git-dir")
            .arg(&bare)
            .args(["ls-tree", "-r", "--name-only", "refs/heads/main"])
            .output()
            .unwrap();
        let tree_files = String::from_utf8_lossy(&ls_tree.stdout);
        assert!(tree_files.contains("README.md"));
        assert!(!tree_files.contains("hero.glb"), "asset file leaked to git remote!");

        // sync_declared_layers_from_config updates paths_json for existing asset layer
        // even when a stale project-level `<project_dir>/layr.toml` holds older layer globs.
        let stale_project_cfg = repo.load_repo_config().unwrap();
        repo.save_repo_config(&stale_project_cfg).unwrap();
        let mut updated_cfg = RepoConfig::load(&main_dir).unwrap();
        updated_cfg.layers.get_mut("assets").unwrap().paths =
            vec!["assets/**".to_string(), "textures/**".to_string()];
        updated_cfg.save(&main_dir).unwrap();
        repo.sync_declared_layers_from_config(None).unwrap();
        assert_eq!(
            repo.get_layer("assets").unwrap().unwrap().paths,
            vec!["assets/**".to_string(), "textures/**".to_string()]
        );

        // line_new_with_options(..., false) MUST exclude Asset layers (just like Private)
        let public_only = repo.line_new_with_options("pub-only", None, None, false).unwrap();
        assert!(public_only.layer_heads.contains_key("main"));
        assert!(!public_only.layer_heads.contains_key("assets"));
        assert!(!Path::new(&public_only.path).join("assets/models/hero.glb").exists());

        // line_new_with_options(..., true) includes Asset layer and materializes its files
        let with_assets = repo.line_new_with_options("full", None, None, true).unwrap();
        assert_eq!(with_assets.layer_heads.get("assets"), Some(&asset_c[0].oid));
        assert_eq!(
            fs::read(Path::new(&with_assets.path).join("assets/models/hero.glb")).unwrap(),
            b"GLB_BINARY_DATA_1234"
        );

        let _ = fs::remove_dir_all(&home);
        let _ = fs::remove_dir_all(&bare);
    }

    #[test]
    fn layer_pins_exact_prefix_and_glob_matching() {
        let home = tmp_home("layer-pins");
        let repo = Repo::init(&home, "pinned").unwrap();
        repo.create_asset_layer("assets", vec!["assets/**".into()], None).unwrap();

        let p1 = repo.pin_layer_path("assets", "assets/hero.glb").unwrap();
        assert_eq!(p1.layer, "assets");
        assert_eq!(p1.path_glob, "assets/hero.glb");

        repo.pin_layer_path("assets", "assets/models/").unwrap();
        repo.pin_layer_path("assets", "assets/**/*.psd").unwrap();
        repo.pin_layer_path("private", "secrets/prod.env").unwrap();

        let asset_pins = repo.list_layer_pins(Some("assets")).unwrap();
        assert_eq!(asset_pins.len(), 3);
        let all_pins = repo.list_layer_pins(None).unwrap();
        assert_eq!(all_pins.len(), 4);

        // Exact match
        assert!(repo.is_path_pinned("assets", "assets/hero.glb").unwrap());
        assert!(repo.is_path_pinned("assets", "./assets/hero.glb").unwrap());
        assert!(!repo.is_path_pinned("assets", "assets/villain.glb").unwrap());

        // Directory prefix match (`assets/models` matches `assets/models/...` but NOT `assets/models_v2/...`)
        assert!(repo.is_path_pinned("assets", "assets/models/tree.glb").unwrap());
        assert!(repo.is_path_pinned("assets", "assets/models/nested/rock.glb").unwrap());
        assert!(!repo.is_path_pinned("assets", "assets/models_v2/tree.glb").unwrap());

        // Glob match
        assert!(repo.is_path_pinned("assets", "assets/ui/icons/logo.psd").unwrap());
        assert!(!repo.is_path_pinned("assets", "assets/ui/icons/logo.png").unwrap());

        // Layer isolation
        assert!(!repo.is_path_pinned("private", "assets/hero.glb").unwrap());
        assert!(repo.is_path_pinned("private", "secrets/prod.env").unwrap());

        // Unpin
        assert!(repo.unpin_layer_path("assets", "assets/models/").unwrap());
        assert!(!repo.unpin_layer_path("assets", "assets/models/").unwrap());
        assert!(!repo.is_path_pinned("assets", "assets/models/tree.glb").unwrap());

        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn sync_mode_and_layer_decl_config_round_trip_and_backwards_compat() {
        let dir = tmp_home("cfg-compat");

        // Legacy layr.toml omitting `sync`, `max_cache_gb`, and `auto_snap`
        let legacy_toml = r#"
[layers.private]
visibility = "private"
paths = [".env*"]

[remotes.origin]
url = "git://example.com/repo.git"
"#;
        fs::write(dir.join("layr.toml"), legacy_toml).unwrap();
        let loaded = RepoConfig::load(&dir).unwrap();
        let priv_decl = loaded.layers.get("private").unwrap();
        assert_eq!(priv_decl.visibility, "private");
        assert_eq!(priv_decl.max_cache_gb, None);
        assert!(!priv_decl.auto_snap);
        let origin = loaded.remotes.get("origin").unwrap();
        assert_eq!(origin.sync, SyncMode::Manual);

        // New v2.6 fields round-trip cleanly
        let mut cfg = loaded;
        cfg.remotes.get_mut("origin").unwrap().sync = SyncMode::Continuous;
        cfg.layers.insert(
            "media".to_string(),
            LayerDecl {
                visibility: "asset".to_string(),
                paths: vec!["media/**".to_string()],
                remote: None,
                max_cache_gb: Some(50),
                auto_snap: true,
            },
        );
        cfg.save(&dir).unwrap();

        let reloaded = RepoConfig::load(&dir).unwrap();
        assert_eq!(reloaded.remotes.get("origin").unwrap().sync, SyncMode::Continuous);
        let media = reloaded.layers.get("media").unwrap();
        assert_eq!(media.visibility, "asset");
        assert_eq!(media.max_cache_gb, Some(50));
        assert!(media.auto_snap);

        // Verify kebab-case serialization
        let serialized = fs::read_to_string(dir.join("layr.toml")).unwrap();
        assert!(serialized.contains("sync = \"continuous\""));
        assert!(serialized.contains("max_cache_gb = 50"));
        assert!(serialized.contains("auto_snap = true"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn import_git_layer_from_local_repo_detects_origin_and_materializes() {
        let home = tmp_home("import-git-layer");
        let src_repo = tmp_home("import-git-layer-src");

        let run_git = |dir: &Path, args: &[&str]| -> String {
            let out = Command::new("git")
                .current_dir(dir)
                .env("GIT_AUTHOR_NAME", "Tester")
                .env("GIT_AUTHOR_EMAIL", "tester@layr.local")
                .env("GIT_COMMITTER_NAME", "Tester")
                .env("GIT_COMMITTER_EMAIL", "tester@layr.local")
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };

        // Build a real multi-commit local Git repository with an `origin` remote
        run_git(&src_repo, &["init"]);
        run_git(&src_repo, &["remote", "add", "origin", "https://example.com/org/internal.git"]);
        fs::create_dir_all(src_repo.join("internal/sub")).unwrap();
        fs::write(src_repo.join("internal/spec.md"), "# Internal Spec v1\n").unwrap();
        run_git(&src_repo, &["add", "."]);
        run_git(&src_repo, &["commit", "-m", "initial internal spec"]);
        let c1 = run_git(&src_repo, &["rev-parse", "HEAD"]);

        fs::write(src_repo.join("internal/sub/data.txt"), "confidential-42\n").unwrap();
        run_git(&src_repo, &["add", "."]);
        run_git(&src_repo, &["commit", "-m", "add nested data"]);
        let c2 = run_git(&src_repo, &["rev-parse", "HEAD"]);

        // Create Layr project with a base `main` commit
        let repo = Repo::init(&home, "monorepo").unwrap();
        let main_dir = std::path::PathBuf::from(repo.get_line("main").unwrap().unwrap().path);
        fs::write(main_dir.join("README.md"), "# Public Base\n").unwrap();
        repo.commit("main", CommitOptions { message: "base".into(), ..Default::default() }).unwrap();

        // Import the local Git repository as a stacked `git` layer (auto-detecting `origin`)
        let (layer, imported_oid) = repo
            .import_git_layer("internal", vec!["internal/**".to_string()], &src_repo, None)
            .unwrap();
        assert_eq!(layer.name, "internal");
        assert_eq!(layer.visibility, LayerVisibility::Git);
        assert_eq!(layer.remote_url.as_deref(), Some("https://example.com/org/internal.git"));
        assert_eq!(imported_oid, c2);

        // Verify ref, commits table, and object pool contents
        let layer_ref = repo
            .get_ref("internal", "refs/layers/internal/heads/main")
            .unwrap()
            .expect("refs/layers/internal/heads/main must be set");
        assert_eq!(layer_ref.target_oid, c2);

        let rec_c2 = repo.get_commit(&c2).unwrap().expect("HEAD commit indexed");
        assert_eq!(rec_c2.layer, "internal");
        assert_eq!(rec_c2.parents, vec![c1.clone()]);
        assert_eq!(rec_c2.message.trim(), "add nested data");
        let rec_c1 = repo.get_commit(&c1).unwrap().expect("ancestor commit indexed");
        assert_eq!(rec_c1.layer, "internal");

        let files = repo.read_commit_files(&rec_c2).unwrap();
        assert_eq!(files.get("internal/spec.md").unwrap().bytes, b"# Internal Spec v1\n");
        assert_eq!(files.get("internal/sub/data.txt").unwrap().bytes, b"confidential-42\n");

        // Verify new line materializes both `main` and imported `internal` git layer
        let dev = repo.line_new("dev", None, None).unwrap();
        assert_eq!(dev.layer_heads.get("internal"), Some(&c2));
        assert_eq!(fs::read_to_string(Path::new(&dev.path).join("README.md")).unwrap(), "# Public Base\n");
        assert_eq!(
            fs::read_to_string(Path::new(&dev.path).join("internal/sub/data.txt")).unwrap(),
            "confidential-42\n"
        );

        // Verify explicit remote_url override takes precedence over `origin`
        let (layer2, imported_oid2) = repo
            .import_git_layer(
                "internal-override",
                vec!["internal/**".to_string()],
                &src_repo,
                Some("ssh://git@custom.host/repo.git".to_string()),
            )
            .unwrap();
        assert_eq!(layer2.remote_url.as_deref(), Some("ssh://git@custom.host/repo.git"));
        assert_eq!(imported_oid2, c2);

        let _ = fs::remove_dir_all(&home);
        let _ = fs::remove_dir_all(&src_repo);
    }
}
