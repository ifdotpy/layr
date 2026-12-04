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
pub use git::{git_fetch_public, git_push_public, import_git_dir_objects, sync_line_dot_git};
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
}
