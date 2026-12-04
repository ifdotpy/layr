pub mod config;
pub mod conflict;
pub mod db;
pub mod git;
pub mod layer;
pub mod model;
pub mod repo;
pub mod revset;

pub use config::{
    CacheDecl, CacheSyncPolicy, CheckDecl, GlobalConfig, LayerDecl, LocalPeerConfig, ProtectDecl,
    RemotePolicyConfig, RepoConfig, layr_home, verify_peer_signature,
};
pub use conflict::{contains_conflict_markers, merge_3way, unified_diff, MergeOutcome};
pub use db::ProjectDb;
pub use git::{
    collect_commit_history, collect_snapshot_objects, git_fetch_public, git_push_public,
    import_git_dir_objects, import_git_objects_batch, sync_line_dot_git,
    sync_line_dot_git_with_alternates,
};
pub use layer::{unlock_peer_layers, LayerRouter};
pub use model::*;
pub use repo::{short_oid, FlatFile, Repo};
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
            CheckDecl { command: "cargo test".to_string(), save_caches: true, peer: None },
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
}
