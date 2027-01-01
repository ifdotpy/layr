#![cfg_attr(test, allow(clippy::disallowed_methods))]
pub mod config;
pub mod conflict;
pub mod db;
mod flat_tree;
pub mod git;
mod git_index;
mod git_store;
pub use git_store::{MirrorReconcile, SyncRefsOutcome, resolve_line_git_dir};
pub mod git_remotes;
pub mod history;
pub mod layer;
pub mod model;
pub mod proc_paths;
pub mod repo;
mod repo_archive;
mod repo_gc;
mod repo_lines;
mod repo_merge;
pub mod revset;
pub mod run_delta;
mod stat_cache;
mod workspace_walk;

pub use config::{
    AuthorConfig, CacheDecl, CacheSyncPolicy, CheckDecl, GitDecl, GlobalConfig, LayerDecl, LinesDecl, LocalPeerConfig,
    ProtectDecl, RemotePolicyConfig, RepoConfig, SyncMode, layr_home, layr_home_env, verify_peer_signature,
};
pub use conflict::{
    MergeOutcome, contains_conflict_markers, extract_conflict_hunks, merge_3way, merge_3way_for_path, merge_3way_union,
    unified_diff,
};
pub use db::ProjectDb;
pub use git::{
    GitImport, GitPushOutcome, git_fetch_public_with_have, git_ls_remote_oid, git_push_public_with_lease, import_git_dir_objects,
    import_git_dir_objects_multi, import_git_objects_batch,
};
pub use history::{RawFileAtRev, normalize_repo_path, path_to_repo_rel};
pub use layer::{LayerRouter, MAIN_LAYER, unlock_peer_layers};
pub use model::*;
pub use repo::{CloneProjectGuard, FlatFile, LineWorkspaceGuard, PreparedMerge, Repo, short_oid};
pub use repo_archive::{ARCHIVE_DIR, ArchiveCandidate, ArchivedLine};
pub use repo_gc::{
    ActivityBackfill, RunStateRemoved, RunStateSkip, RunStateSweep, dir_contains_project_db, discover_project_dirs,
};
pub use repo_lines::{NativeOnlyRef, NativeRefImportReport, shell_quote_arg};
pub use revset::{RevsetContext, eval_revset};

/// True when `path` is equal to or inside `root`, resolving symlinks when possible.
pub fn path_is_within(path: &std::path::Path, root: &std::path::Path) -> bool {
    let canon_root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let canon_path = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    canon_path == canon_root || canon_path.starts_with(&canon_root)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::Path;
    use std::process::Command;

    struct TempDir(std::path::PathBuf);
    impl std::ops::Deref for TempDir {
        type Target = std::path::Path;
        fn deref(&self) -> &Self::Target {
            &self.0
        }
    }
    impl AsRef<std::path::Path> for TempDir {
        fn as_ref(&self) -> &std::path::Path {
            &self.0
        }
    }
    impl AsRef<std::ffi::OsStr> for TempDir {
        fn as_ref(&self) -> &std::ffi::OsStr {
            self.0.as_os_str()
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn tmp_home(name: &str) -> TempDir {
        let p = std::env::temp_dir().join(format!("layr2-core-{}-{}-{}", name, std::process::id(), rand::random::<u32>()));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        TempDir(p)
    }

    #[test]
    fn worktree_scan_ignores_only_vanished_registrations() -> anyhow::Result<()> {
        let home = tmp_home("scan-close");
        let dir = home.join("closing");
        fs::create_dir(&dir)?;
        let scan = |close: bool| {
            crate::git_store::visit_worktrees(fs::read_dir(&home)?, None, |path| {
                if close {
                    fs::remove_dir(path)?;
                }
                fs::read_to_string(path.join("gitdir"))?;
                Ok(())
            })
        };
        assert!(scan(false).is_err());
        scan(true)?;
        assert!(!dir.exists());
        Ok(())
    }

    #[test]
    fn failed_live_registration_releases_branch_without_removing_git() -> anyhow::Result<()> {
        let home = tmp_home("failed-live");
        let repo = Repo::init(&home, "demo")?;
        for name in ["empty", "work"] {
            if name == "work" {
                fs::write(repo.project_dir.join("lines/main/file"), "base")?;
                snap_msg(&repo, "main", "base");
            }
            let mut line = repo.get_line("main")?.unwrap();
            line.name = name.into();
            line.path = home.join(name).display().to_string();
            line.mount_kind = "fuse".into();
            line.storage_id = Some(Repo::new_line_storage_id());
            let branch = format!("refs/heads/{name}");
            line.attached_ref = Some(branch.clone());
            let dir = repo.prepare_fuse_git(&line)?;
            assert!(repo.check_branch_owner(&branch, None).is_err());
            repo.abandon_fuse_git(&line)?;
            assert!(dir.join("locked").is_file());
            if let Some(tip) = line.layer_heads.get("main") {
                assert_eq!(fs::read_to_string(dir.join("HEAD"))?.trim(), tip);
            }
            repo.check_branch_owner(&branch, None)?;
            repo.line_new(name, None, None)?;
        }
        Ok(())
    }

    #[test]
    fn head_transition_repairs_interrupted_snap_under_lock() -> anyhow::Result<()> {
        let home = tmp_home("head-transition");
        let repo = Repo::init(&home, "demo")?;
        let main = repo.project_dir.join("lines/main");
        fs::write(main.join("seed"), "base")?;
        snap_msg(&repo, "main", "base");
        let lock = resolve_line_git_dir(&main)?.join("index.lock");
        fs::write(&lock, "busy")?;
        fs::write(main.join("seed"), "snapped")?;
        assert!(repo.commit("main", CommitOptions { message: "snap".into(), ..Default::default() }).is_err());
        fs::remove_file(lock)?;
        assert!(repo.has_pending_workspace_op("main")?);
        let mut line = repo.get_line("main")?.unwrap();
        let old = line.layer_heads.clone();
        let parent = repo.get_commit(&old["main"])?.unwrap().parents[0].clone();
        line.layer_heads.insert("main".into(), parent.clone());
        let ws = repo.lock_line_workspace("main")?;
        repo.apply_line_main_head_with_op(&line, &old, &parent, "rebase", "move head", ws)?;
        assert!(!repo.has_pending_workspace_op("main")?);
        assert_eq!(fs::read_to_string(main.join("seed"))?, "base");
        repo.check_line_git_head_synced(&repo.get_line("main")?.unwrap())
    }

    #[cfg(unix)]
    #[test]
    fn archive_rejects_symlink_registration_but_accepts_finder_metadata() -> anyhow::Result<()> {
        let home = tmp_home("archive-registration");
        let repo = Repo::init(&home, "demo")?;
        repo.line_new("work", None, None)?;
        let registrations = repo.common_git().join("worktrees");
        fs::write(registrations.join(".DS_Store"), "metadata")?;
        let link = registrations.join("foreign");
        std::os::unix::fs::symlink(&home, &link)?;
        let error = repo.line_archive("work", None, None).unwrap_err();
        assert!(error.to_string().contains("invalid worktree registration"), "{error:#}");
        fs::remove_file(link)?;
        repo.line_archive("work", None, None)?;
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn archive_rejects_absent_gitfile_under_aliased_workspace() -> anyhow::Result<()> {
        let home = tmp_home("archive-alias");
        let repo = Repo::init(&home, "demo")?;
        let work = repo.line_new("work", None, None)?;
        let alias = home.join("alias");
        std::os::unix::fs::symlink(&work.path, &alias)?;
        let dir = repo.common_git().join("worktrees/foreign");
        fs::create_dir(&dir)?;
        fs::write(dir.join("HEAD"), "ref: refs/heads/foreign\n")?;
        fs::write(dir.join("gitdir"), format!("{}/absent/.git\n", alias.display()))?;
        let error = repo.line_archive("work", None, None).unwrap_err();
        assert!(error.to_string().contains("linked Git worktrees"), "{error:#}");
        assert!(repo.get_line("work")?.is_some());
        Ok(())
    }

    #[test]
    fn worktree_ownership_handles_finder_files_and_compact_symrefs() -> anyhow::Result<()> {
        let home = tmp_home("compact-ref");
        let repo = Repo::init(&home, "demo")?;
        let root = repo.common_git().join("worktrees");
        fs::write(root.join(".DS_Store"), "metadata")?;
        repo.check_branch_owner("refs/heads/foo", None)?;
        fs::create_dir(root.join("other"))?;
        fs::write(root.join("other/HEAD"), "ref:refs/heads/foo\n")?;
        assert!(repo.check_branch_owner("refs/heads/foo", None).is_err());
        assert!(Repo::linked_worktree_heads(&repo.common_git())?.contains("refs/heads/foo"));
        fs::remove_file(root.join("other/HEAD"))?;
        assert!(Repo::linked_worktree_heads(&repo.common_git()).is_err());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn aliased_pool_adds_import_packs_once() -> anyhow::Result<()> {
        let home = tmp_home("alt-alias");
        let repo = Repo::init(&home, "demo")?;
        let alias = home.join("alias");
        std::os::unix::fs::symlink(&home, &alias)?;
        let alt = repo.common_git().join("objects/info/alternates");
        fs::write(&alt, format!("{}\n", alias.join(repo.pool.git_objects_dir().strip_prefix(&home)?).display()))?;
        fs::create_dir_all(repo.git_packs_dir())?;
        for _ in 0..2 {
            assert!(repo.sync_git_alternates_if_stale());
        }
        assert_eq!(fs::read_to_string(alt)?.lines().filter(|l| Path::new(l) == repo.git_packs_dir()).count(), 1);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn reattach_checks_both_git_directories_and_rolls_back() -> anyhow::Result<()> {
        let home = tmp_home("reattach");
        let repo = Repo::init(&home, "demo")?;
        fs::write(repo.project_dir.join("lines/main/file"), "seed")?;
        let oid = snap_msg(&repo, "main", "seed")[0].oid.clone();
        let external = tmp_home("reattach-ext");
        let line = repo.line_new("ext", None, Some(&external))?;
        let dg = repo.line_git_dir(&line);
        repo.line_delete("ext", false)?;
        let attach = || git::reattach_head(&dg, line.storage_key(), "refs/heads/ext", Some(&oid));
        for path in [repo.common_git().join("refs/heads"), dg.join("HEAD")] {
            let saved = path.with_extension("saved");
            fs::rename(&path, &saved)?;
            std::os::unix::fs::symlink(&saved, &path)?;
            assert!(attach().is_err(), "{}", path.display());
            fs::remove_file(&path)?;
            fs::rename(saved, path)?;
        }
        fs::write(dg.join("HEAD.lock"), "busy")?;
        assert!(attach().is_err());
        assert!(git::resolve_git_ref_oid(&repo.common_git(), "refs/heads/ext").is_none());
        fs::remove_file(dg.join("HEAD.lock"))?;
        attach()?;
        assert_eq!(fs::read_to_string(dg.join("HEAD"))?.trim(), "ref: refs/heads/ext");
        Ok(())
    }

    #[test]
    fn aborted_line_operation_releases_published_branch() -> anyhow::Result<()> {
        let home = tmp_home("abort-op");
        let repo = Repo::init(&home, "demo")?;
        fs::write(repo.project_dir.join("lines/main/file"), "seed")?;
        snap_msg(&repo, "main", "seed");
        let existing = repo.line_new("existing", None, None)?;
        repo.db.write(|tx| {
            tx.execute_batch("CREATE TRIGGER reject_op BEFORE INSERT ON op_log BEGIN SELECT RAISE(ABORT, 'op failed'); END;")?;
            Ok(())
        })?;
        assert!(repo.line_new("aborted", None, None).is_err());
        assert!(repo.get_line("aborted")?.is_none());
        assert!(git::resolve_git_ref_oid(&repo.common_git(), "refs/heads/aborted").is_none());
        assert!(repo.line_delete("existing", false).is_err());
        assert!(repo.get_line("existing")?.is_some());
        repo.check_line_git_head_synced(&existing)?;
        Ok(())
    }

    fn snap_msg(repo: &Repo, line: &str, msg: &str) -> Vec<CommitRecord> {
        repo.commit(line, CommitOptions { message: msg.into(), ..Default::default() }).unwrap()
    }

    fn seed_legacy_project(home: &Path, pdir: &Path, seed: &str, pname: &str, payload: &str) -> String {
        fs::create_dir_all(pdir.parent().unwrap()).unwrap();
        let r_tmp = Repo::init(home, seed).unwrap();
        let _ = fs::remove_dir(pdir);
        fs::rename(&r_tmp.project_dir, pdir).unwrap();
        let _ = fs::remove_file(pdir.join("lines/main/.git"));
        let _ = fs::remove_dir_all(pdir.join("common.git/worktrees"));
        fs::create_dir_all(pdir.join("common.git/worktrees")).unwrap();
        let main_p = pdir.join("lines/main").to_string_lossy().to_string();
        ProjectDb::open(pdir.join("meta.sqlite"))
            .unwrap()
            .write(|tx| {
                tx.execute("UPDATE lines SET path = ?1 WHERE name = 'main'", rusqlite::params![main_p])?;
                Ok(())
            })
            .unwrap();
        let opened = if pname.contains('/') {
            Repo::open_dir(home, pdir.to_path_buf(), pname.to_string()).unwrap()
        } else {
            Repo::open(home, pname).unwrap()
        };
        opened.refresh_line_git(MAIN_LAYER).unwrap();
        fs::write(pdir.join("lines/main/f.txt"), payload).unwrap();
        let _ = opened.commit(MAIN_LAYER, CommitOptions { message: format!("c-{pname}"), ..Default::default() }).unwrap();
        opened.get_line(MAIN_LAYER).unwrap().unwrap().layer_heads[MAIN_LAYER].clone()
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
        let pushed_oid = repo.push_layer_to_git_remote_with_lease(MAIN_LAYER, bare.to_str().unwrap(), "main", None).unwrap();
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
        let git_log = Command::new("git").current_dir(&main_dir).args(["rev-parse", "HEAD"]).output().unwrap();
        assert!(git_log.status.success());
        assert_eq!(String::from_utf8_lossy(&git_log.stdout).trim(), pub_commits[0].oid);
    }

    /// A cache-scope scan holds the archive-move lock from its DB read to the end of its symlink
    /// scan. The hook runs inside that window and archives the line only if it can take the lock
    /// exclusively; without the lock the folder would leave `lines/` mid-scan and the scope only
    /// its symlink names would look unreferenced.
    #[test]
    fn cache_scope_scan_holds_archive_moves_until_its_symlink_scan_ends() -> anyhow::Result<()> {
        use std::cell::Cell;
        thread_local! { static SAW: Cell<&'static str> = const { Cell::new("not run") }; }
        fn archive_feat_if_unlocked(repo: &Repo) {
            crate::repo::SCOPE_SCAN_HOOK.with(|h| h.set(None));
            let path = repo.project_dir.join("locks/archive-move.lock");
            let lock = fs::OpenOptions::new().create(true).truncate(false).write(true).open(path).unwrap();
            let state = if lock.try_lock().is_ok() {
                drop(lock);
                repo.line_archive("feat", None, None).unwrap();
                "moved"
            } else {
                "blocked"
            };
            SAW.with(|s| s.set(state));
        }
        let home = tmp_home("scope-scan-move");
        let repo = Repo::init(&home, "project")?;
        fs::write(repo.project_dir.join("lines/main/a.txt"), "a")?;
        snap_msg(&repo, "main", "seed");
        let feat = repo.line_new("feat", None, None)?;
        let scope = repo.project_dir.join("caches/shared-scope");
        fs::create_dir_all(&scope)?;
        std::os::unix::fs::symlink(&scope, Path::new(&feat.path).join("linked"))?;

        crate::repo::SCOPE_SCAN_HOOK.with(|h| h.set(Some(archive_feat_if_unlocked)));
        let scopes = repo.referenced_cache_scopes(false)?;
        assert_eq!(SAW.with(|s| s.get()), "blocked", "an archive must not move a workspace inside the scan");
        assert!(scopes.contains("shared-scope"), "{scopes:?}");
        // After the scan the archive runs, and the scope is found through archive/.
        repo.line_archive("feat", None, None)?;
        assert!(repo.referenced_cache_scopes(false)?.contains("shared-scope"));
        Ok(())
    }

    #[test]
    fn undo_closed_volume_line_restores_a_managed_native_directory() -> anyhow::Result<()> {
        let home = tmp_home("undo-volume");
        let repo = Repo::init(&home, "project")?;
        let main = repo.project_dir.join("lines/main");
        fs::write(main.join("input"), "original")?;
        repo.commit("main", CommitOptions { message: "base".into(), ..Default::default() })?;
        let mut line = repo.get_line("main")?.unwrap();
        line.name = "volume".into();
        line.storage_id = Some(Repo::new_line_storage_id());
        line.path = home.join("unmounted/lines/volume").display().to_string();
        line.is_attached = true;
        line.mount_kind = "fuse".into();
        line.attached_ref = None;
        repo.prepare_fuse_git(&line)?;
        repo.register_fuse_line(&line)?;
        // Both the deletion and the preceding commit captured a volume path.
        fs::write(main.join("input"), "updated")?;
        repo.commit("main", CommitOptions { message: "update".into(), ..Default::default() })?;
        repo.line_delete("volume", true)?;
        for _ in 0..2 {
            repo.undo()?;
            let restored = repo.get_line("volume")?.unwrap();
            assert!(!restored.is_attached);
            assert_eq!(restored.mount_kind, "native");
            let root = repo.project_dir.join("lines/volume");
            assert_eq!(std::path::Path::new(&restored.path), root);
            assert_eq!(fs::read(root.join("input"))?, b"original");
            repo.status("volume")?;
        }
        fs::remove_dir_all(&home)?;
        Ok(())
    }

    #[test]
    fn first_class_conflicts_protected_ref_and_undo_and_line_fork_and_overlap() {
        let home = tmp_home("conflicts-undo");
        let repo = Repo::init(&home, "app").unwrap();
        let main_dir = std::path::PathBuf::from(repo.get_line("main").unwrap().unwrap().path);
        fs::write(main_dir.join("code.rs"), "line1\nshared\nline3\n").unwrap();
        let base = snap_msg(&repo, "main", "base");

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
        assert_eq!(fs::read_to_string(Path::new(&forked.path).join("code.rs")).unwrap(), "line1\nfrom-agent-1\nline3\n");

        // Commit both sides and merge agent-2 into agent-1 -> first-class conflict in commit!
        snap_msg(&repo, "agent-1", "a1");
        let c2 = snap_msg(&repo, "agent-2", "a2");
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
            assert!(out.status.success(), "git {:?} failed: {}", args, String::from_utf8_lossy(&out.stderr));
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
        run_git(&src, &["update-index", "--add", "--cacheinfo", &format!("160000,{fake_submod},ext/submod")]);
        fs::write(src.join("root.txt"), "root file\n").unwrap();
        run_git(&src, &["add", "root.txt"]);
        run_git(&src, &["commit", "-m", "commit 3"]);
        let c3 = GitOid::from_hex(&run_git(&src, &["rev-parse", "HEAD"])).unwrap();
        let root_blob = GitOid::from_hex(&run_git(&src, &["rev-parse", "HEAD:root.txt"])).unwrap();
        let nested_blob = GitOid::from_hex(&run_git(&src, &["rev-parse", "HEAD:nested/sub/hello.txt"])).unwrap();

        // Repack the source repo so all objects live in a packfile.
        run_git(&src, &["repack", "-ad"]);
        let src_git_dir = src.join(".git");

        let repo = Repo::init(&home, "demo").unwrap();

        // 1. import_git_objects_batch imports objects + gracefully ignores missing OIDs and duplicates!
        let snap = vec![c3, root_blob, nested_blob];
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

        let hist_all = vec![c3, c2, c1];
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
        let alts = fs::read_to_string(repo.common_git().join("objects/info/alternates")).unwrap();
        let alt_lines: Vec<&str> = alts.lines().collect();
        assert_eq!(alt_lines.len(), 2);
        assert_eq!(alt_lines[0], repo.pool.git_objects_dir().to_string_lossy());
        assert_eq!(alt_lines[1], repo.git_packs_dir().to_string_lossy());

        // Real `git cat-file -p` inside the line reads `old_blob` straight from `git-packs/`!
        let old_content = run_git(&main_dir, &["cat-file", "-p", &old_blob.to_hex()]);
        assert_eq!(old_content, "only in commit 1");

        // 5. save_repo_config and load_repo_config agree atomically.
        let mut rcfg = RepoConfig::default();
        rcfg.checks
            .insert("fast".to_string(), CheckDecl { command: "./test".to_string(), save_caches: true, ..Default::default() });
        rcfg.caches.insert(
            "output-cache".to_string(),
            CacheDecl { path: "target".to_string(), adapter: "example".to_string(), history: None, limit_gb: None },
        );
        repo.save_repo_config(&rcfg).unwrap();
        assert!(repo.project_dir.join("layr.toml").is_file());
        let loaded = repo.load_repo_config().unwrap();
        assert_eq!(loaded.checks, rcfg.checks);
        assert_eq!(loaded.caches, rcfg.caches);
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
        snap_msg(&repo, "main", "files");
        fs::write(main_dir.join(".gitignore"), "artifacts/\n*.dxf\napi/\n").unwrap();
        snap_msg(&repo, "main", "ignore");

        // An untracked file that matches .gitignore stays ignored.
        fs::write(main_dir.join("artifacts/run/new.png"), b"new").unwrap();
        fs::write(main_dir.join("other.dxf"), "dxf\n").unwrap();

        let status = repo.status("main").unwrap();
        let changed: Vec<String> = status.changes_by_layer.values().flatten().map(|c| c.path.clone()).collect();
        assert!(changed.is_empty(), "tracked ignored files must not show as changed: {changed:?}");

        // A commit of an unrelated edit keeps the tracked ignored files in the tree.
        fs::write(main_dir.join("a.txt"), "a1\n").unwrap();
        let c = snap_msg(&repo, "main", "edit")[0].clone();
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
        let m0 = snap_msg(&repo, "main", "M0")[0].clone();

        // Push M0 to bare git remote.
        repo.push_layer_to_git_remote_with_lease(MAIN_LAYER, bare.to_str().unwrap(), "main", None).unwrap();

        // Advance main to M1 and M2 locally (ahead of remote!).
        fs::write(main_dir.join("a.txt"), "m1\n").unwrap();
        let m1 = snap_msg(&repo, "main", "M1")[0].clone();
        fs::write(main_dir.join("b.txt"), "m2\n").unwrap();
        let m2 = snap_msg(&repo, "main", "M2")[0].clone();

        // Defect #3: fetch from git remote MUST NOT rewind local refs/heads/main when local is ahead!
        let (fetched_tip, _, _) = repo.fetch_from_git_remote_stats(Some("github"), bare.to_str().unwrap(), "main").unwrap();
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
        repo.db
            .write(|tx| {
                tx.execute(
                    "UPDATE lines SET layer_heads_json = ?1 WHERE name = 'dev'",
                    rusqlite::params![serde_json::to_string(&dev_rec.layer_heads)?],
                )?;
                Ok(())
            })
            .unwrap();
        repo.refresh_line_git("dev").unwrap();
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
        repo.db
            .write(|tx| {
                tx.execute(
                    "UPDATE lines SET layer_heads_json = ?1 WHERE name = 'dev'",
                    rusqlite::params![serde_json::to_string(&dev_rec.layer_heads)?],
                )?;
                Ok(())
            })
            .unwrap();
        repo.refresh_line_git("dev").unwrap();
        // Advance main to M3
        fs::write(main_dir.join("c.txt"), "m3\n").unwrap();
        let m3 = snap_msg(&repo, "main", "M3")[0].clone();

        // Rebase dev onto M3: MUST replay ONLY F1 and F3 (2 commits), preserving Alice & Bob as authors!
        let rb = repo.rebase("dev", &m3.oid).unwrap();
        assert!(!rb.has_conflicts);
        let top = repo.get_commit(&rb.commit_oid).unwrap().unwrap();
        assert_eq!(top.message.trim(), "F3 by Bob");
        assert_eq!(top.author, "Bob Dev <bob@example.com>");
        let prev = repo.get_commit(&top.parents[0]).unwrap().unwrap();
        assert_eq!(prev.message.trim(), "F1 by Alice");
        assert_eq!(prev.author, "Alice Dev <alice@example.com>");
        assert_eq!(prev.parents, vec![m3.oid.clone()], "rebase MUST stop at M3 and NOT replay M0/M1 to root!");
        assert_eq!(fs::read_to_string(dev_dir.join("alice.txt")).unwrap(), "from-alice\n");
        assert_eq!(fs::read_to_string(dev_dir.join("bob.txt")).unwrap(), "from-bob\n");
        assert_eq!(fs::read_to_string(dev_dir.join("c.txt")).unwrap(), "m3\n");

        // Conflicted HEAD immediately after merge MUST report Conflicted in status (without editing file)!
        let c_a = repo.line_new("conf-a", Some(&m3.oid), None).unwrap();
        let c_b = repo.line_new("conf-b", Some(&m3.oid), None).unwrap();
        fs::write(Path::new(&c_a.path).join("a.txt"), "side-a\n").unwrap();
        snap_msg(&repo, "conf-a", "side-a");
        fs::write(Path::new(&c_b.path).join("a.txt"), "side-b\n").unwrap();
        let cb = snap_msg(&repo, "conf-b", "side-b");
        let cm = repo.merge("conf-a", &cb[0].oid).unwrap();
        assert!(cm.has_conflicts);
        let st_after_merge = repo.status("conf-a").unwrap();
        let main_changes = st_after_merge.changes_by_layer.get("main").expect("conflicted head must show in status");
        assert!(
            main_changes.iter().any(|f| f.path == "a.txt" && f.kind == FileChangeKind::Conflicted),
            "expected a.txt Conflicted right after merge, got {main_changes:?}"
        );
    }

    #[test]
    fn cas_finalization_and_barrier_synchronized_git_lease_race() {
        let home = tmp_home("cas-final-race");
        let bare = tmp_home("cas-final-bare");
        assert!(Command::new("git").args(["init", "--bare", bare.to_str().unwrap()]).status().unwrap().success());

        let repo = Repo::init(&home, "demo").unwrap();
        let main_dir = std::path::PathBuf::from(repo.get_line("main").unwrap().unwrap().path);
        fs::write(main_dir.join("a.txt"), "base\n").unwrap();
        let base_c = snap_msg(&repo, "main", "base")[0].clone();
        let base_oid = layr_objects::GitOid::from_hex(&base_c.oid).unwrap();
        crate::git::git_push_public_outcome(&repo.pool, bare.to_str().unwrap(), &base_oid, "refs/heads/main").unwrap();

        // 1. Barrier-synchronized server-side `--force-with-lease` race:
        //    Both threads pass the `ls-remote` pre-check seeing `base_oid`, synchronize on a
        //    Barrier AFTER pre-check, then race `git push --force-with-lease=refs/heads/main:B`.
        //    Exactly ONE wins, and the loser MUST be rejected by `receive-pack` ("lease rejected").
        let l1 = repo.line_new("racer1", Some(&base_c.oid), None).unwrap();
        let l2 = repo.line_new("racer2", Some(&base_c.oid), None).unwrap();
        fs::write(Path::new(&l1.path).join("r1.txt"), "one\n").unwrap();
        let c1 = snap_msg(&repo, "racer1", "r1")[0].clone();
        fs::write(Path::new(&l2.path).join("r2.txt"), "two\n").unwrap();
        let c2 = snap_msg(&repo, "racer2", "r2")[0].clone();
        let oid1 = layr_objects::GitOid::from_hex(&c1.oid).unwrap();
        let oid2 = layr_objects::GitOid::from_hex(&c2.oid).unwrap();

        let barrier = std::sync::Barrier::new(2);
        let bare_url = bare.to_str().unwrap();
        let (r1, r2) = std::thread::scope(|s| {
            let h1 = s.spawn(|| {
                git::push_ref(
                    &repo.pool,
                    bare_url,
                    &oid1,
                    "refs/heads/main",
                    git::PushMode::FastForward(Some(&base_oid)),
                    None,
                    Some(&barrier),
                )
            });
            let h2 = s.spawn(|| {
                git::push_ref(
                    &repo.pool,
                    bare_url,
                    &oid2,
                    "refs/heads/main",
                    git::PushMode::FastForward(Some(&base_oid)),
                    None,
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
            (Err(e), Ok(_)) | (Ok(_), Err(e)) => e.to_string(),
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
        let mut line_for_c1 = repo.get_line("main").unwrap().unwrap();
        line_for_c1.layer_heads.insert("main".into(), c1.oid.clone());
        let mut line_for_c2 = repo.get_line("main").unwrap().unwrap();
        line_for_c2.layer_heads.insert("main".into(), c2.oid.clone());
        let cas_barrier = std::sync::Barrier::new(2);
        let (cas1, cas2) = std::thread::scope(|s| {
            let h1 = s.spawn(|| {
                cas_barrier.wait();
                repo.update_line_main_head_cas(&line_for_c1, &[], &base_c.oid, Some(&base_c.oid), &c1.oid, None, &[])
            });
            let h2 = s.spawn(|| {
                cas_barrier.wait();
                repo.update_line_main_head_cas(&line_for_c2, &[], &base_c.oid, Some(&base_c.oid), &c2.oid, None, &[])
            });
            (h1.join().unwrap(), h2.join().unwrap())
        });
        assert_eq!(
            (cas1.is_ok() as u8) + (cas2.is_ok() as u8),
            1,
            "exactly one concurrent SQLite CAS must win: cas1={cas1:?} cas2={cas2:?}"
        );
        let (winner_oid, cas_loser_err) = match (&cas1, &cas2) {
            (Ok(_), Err(e)) => (c1.oid.as_str(), e),
            (Err(e), Ok(_)) => (c2.oid.as_str(), e),
            _ => unreachable!(),
        };
        assert!(cas_loser_err.is::<crate::repo::MergeTargetChanged>());
        let cas_loser_err = cas_loser_err.to_string();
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
        let mut restore_line = repo.get_line("main").unwrap().unwrap();
        restore_line.layer_heads.insert("main".into(), base_c.oid.clone());
        repo.update_line_main_head_cas(&restore_line, &[], winner_oid, Some(winner_oid), &base_c.oid, None, &[]).unwrap();
        repo.clear_workspace_sync_pending("main", &restore_line.layer_heads).unwrap();
        repo.refresh_line_git("main").unwrap();
        fs::write(resolve_line_git_dir(&main_dir).unwrap().join("index.lock"), "locked").unwrap();
        fs::write(main_dir.join("a.txt"), "v2-retry\n").unwrap();
        let commit_err = repo
            .commit("main", CommitOptions { message: "v2 blocked".into(), ..Default::default() })
            .expect_err("commit must fail closed while .git/index.lock blocks read-tree");
        assert!(commit_err.to_string().contains("read-tree"));
        // Remove the lock and retry `refresh_line_git("main")` on the SAME new OID:
        // because neither `refs/heads/main` nor `layr-index-synced` was written before
        // `read-tree` + `update-index` succeeded, the retry MUST re-run index sync!
        fs::remove_file(resolve_line_git_dir(&main_dir).unwrap().join("index.lock")).unwrap();
        repo.refresh_line_git("main").unwrap();
        let head_after = Command::new("git").current_dir(&main_dir).args(["rev-parse", "HEAD^{tree}"]).output().unwrap();
        assert!(
            head_after.status.success(),
            "git rev-parse HEAD^{{tree}} failed: {}",
            String::from_utf8_lossy(&head_after.stderr)
        );
        let wt_after = Command::new("git").current_dir(&main_dir).args(["write-tree"]).output().unwrap();
        assert!(wt_after.status.success(), "git write-tree failed: {}", String::from_utf8_lossy(&wt_after.stderr));
        let head_tree = String::from_utf8_lossy(&head_after.stdout).trim().to_string();
        let write_tree = String::from_utf8_lossy(&wt_after.stdout).trim().to_string();
        assert_eq!(head_tree.len(), 40);
        assert_eq!(write_tree, head_tree, "same-OID retry after failed read-tree MUST repair .git/index to match HEAD^{{tree}}");
        let st_after = Command::new("git").current_dir(&main_dir).args(["status", "--porcelain"]).output().unwrap();
        assert!(st_after.status.success(), "git status --porcelain failed: {}", String::from_utf8_lossy(&st_after.stderr));
        assert_eq!(String::from_utf8_lossy(&st_after.stdout).trim(), "", "git status must be clean after same-OID refresh retry");
    }

    #[test]
    fn upgrade_staged_preserve_refresh_failure_same_candidate_lease_and_workspace_repair() {
        let home = tmp_home("v2018-regressions");
        let bare = tmp_home("v2018-bare");
        assert!(Command::new("git").args(["init", "--bare", bare.to_str().unwrap()]).status().unwrap().success());

        let repo = Repo::init(&home, "demo").unwrap();
        let main_dir = std::path::PathBuf::from(repo.get_line("main").unwrap().unwrap().path);
        fs::write(main_dir.join("a.txt"), "base\n").unwrap();
        let base_c = snap_msg(&repo, "main", "base")[0].clone();
        let base_oid = layr_objects::GitOid::from_hex(&base_c.oid).unwrap();

        // 1. Upgrade staged-change preservation: simulate upgrading from <= v2.0.16 where
        //    `layr-index-synced` does not exist yet while the user has a staged file.
        let _ = fs::remove_file(resolve_line_git_dir(&main_dir).unwrap().join("layr-index-synced"));
        fs::write(main_dir.join("staged.txt"), "keep-me-staged\n").unwrap();
        assert!(Command::new("git").current_dir(&main_dir).args(["add", "staged.txt"]).status().unwrap().success());
        repo.refresh_line_git("main").unwrap();
        let cached = Command::new("git").current_dir(&main_dir).args(["diff", "--cached", "--name-only"]).output().unwrap();
        assert!(cached.status.success());
        assert_eq!(
            String::from_utf8_lossy(&cached.stdout).trim(),
            "staged.txt",
            "first refresh after upgrade MUST NOT discard staged index changes at unchanged HEAD!"
        );
        // Clean up staged file for remaining assertions.
        assert!(Command::new("git").current_dir(&main_dir).args(["rm", "-f", "staged.txt"]).status().unwrap().success());

        // 2. Direct `update-index --refresh` failure branch (AFTER `read-tree --reset` succeeds!):
        //    Remove `.git/index` and `.git/layr-index-synced`, pass a non-existent work-tree dir
        //    so `read-tree --reset` recreates `.git/index` and then `update-index --refresh` fails.
        let dot_git = resolve_line_git_dir(&main_dir).unwrap();
        let _ = fs::remove_file(dot_git.join("index"));
        let _ = fs::remove_file(dot_git.join("layr-index-synced"));
        let missing_wt = home.join("does-not-exist-worktree");
        let refs_map = std::collections::BTreeMap::from([("refs/heads/main".to_string(), base_oid)]);
        let ui_err = crate::git::sync_line_dot_git_with_alternates(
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
        assert!(dot_git.join("index").is_file(), "read-tree recreated index before refresh failed");
        assert!(
            !dot_git.join("layr-index-synced").is_file(),
            "layr-index-synced must NOT be written when update-index --refresh failed"
        );
        // Retrying on the SAME OID with the real `main_dir` MUST still run refresh & write marker!
        crate::git::sync_line_dot_git_with_alternates(&main_dir, &dot_git, &repo.pool, "main", Some(&base_oid), &refs_map, &[])
            .unwrap();
        assert_eq!(fs::read_to_string(dot_git.join("layr-index-synced")).unwrap().trim(), base_c.oid);

        // 3. Concurrent identical-candidate leased push (`--porcelain` `=` detection):
        //    Two threads both pass pre-check seeing `base_oid`, synchronize on a Barrier, and
        //    push the EXACT SAME candidate `c1` with `--expect base_oid`. Exactly ONE succeeds;
        //    the other fails with "already installed concurrently" (or lease rejected).
        crate::git::git_push_public_outcome(&repo.pool, bare.to_str().unwrap(), &base_oid, "refs/heads/main").unwrap();
        let feat = repo.line_new("feat", Some(&base_c.oid), None).unwrap();
        fs::write(Path::new(&feat.path).join("feat.txt"), "hello\n").unwrap();
        let feat_c = snap_msg(&repo, "feat", "feat")[0].clone();
        let feat_oid = layr_objects::GitOid::from_hex(&feat_c.oid).unwrap();
        let barrier = std::sync::Barrier::new(2);
        let bare_url = bare.to_str().unwrap();
        let (p1, p2) = std::thread::scope(|s| {
            let h1 = s.spawn(|| {
                git::push_ref(
                    &repo.pool,
                    bare_url,
                    &feat_oid,
                    "refs/heads/main",
                    git::PushMode::FastForward(Some(&base_oid)),
                    None,
                    Some(&barrier),
                )
            });
            let h2 = s.spawn(|| {
                git::push_ref(
                    &repo.pool,
                    bare_url,
                    &feat_oid,
                    "refs/heads/main",
                    git::PushMode::FastForward(Some(&base_oid)),
                    None,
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
            (Ok(_), Err(e)) | (Err(e), Ok(_)) => e.to_string(),
            _ => unreachable!(),
        };
        assert!(
            loser.contains("already installed concurrently") || loser.contains("lease rejected"),
            "expected already-installed or lease-rejected diagnostic, got: {loser}"
        );

        // 4. Won CAS followed by failed `.git` refresh leaves durable pending marker, and the
        //    next `status("main")` automatically repairs the workspace + `.git` and clears it!
        fs::write(resolve_line_git_dir(&main_dir).unwrap().join("index.lock"), "locked").unwrap();
        let prep = repo.prepare_merge_candidate_with_expect("main", &feat_c.oid, Some(&base_c.oid)).unwrap();
        let merge_err =
            repo.finish_prepared_merge(prep).expect_err("finish_prepared_merge must fail when .git/index.lock blocks refresh");
        assert!(merge_err.to_string().contains("read-tree"));
        // DB CAS won (head is now feat_c.oid), remove lock and invoke `status` -> auto-repairs!
        fs::remove_file(resolve_line_git_dir(&main_dir).unwrap().join("index.lock")).unwrap();
        let st = repo.status("main").unwrap();
        assert_eq!(st.layer_heads.get("main").map(String::as_str), Some(feat_c.oid.as_str()));
        assert!(st.changes_by_layer.values().all(|v| v.is_empty()));
        assert_eq!(fs::read_to_string(main_dir.join("feat.txt")).unwrap(), "hello\n");
        let git_st = Command::new("git").current_dir(&main_dir).args(["status", "--porcelain"]).output().unwrap();
        assert!(git_st.status.success());
        assert_eq!(String::from_utf8_lossy(&git_st.stdout).trim(), "");
    }

    #[test]
    fn asset_layer_encryption_zero_leak_grant_sync_and_line_new_exclusion() {
        let home = tmp_home("asset-layer");
        let bare = tmp_home("asset-bare");
        assert!(Command::new("git").args(["init", "--bare", bare.to_str().unwrap()]).status().unwrap().success());

        let repo = Repo::init(&home, "studio").unwrap();
        let asset = repo.create_asset_layer("assets", vec!["assets/**".to_string()], Some(25)).unwrap();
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
        assert!(repo.commit("main", CommitOptions { message: "mixed".into(), ..Default::default() }).is_err());

        let pub_c = repo
            .commit("main", CommitOptions { message: "add readme".into(), layer: Some("main".into()), ..Default::default() })
            .unwrap();
        let asset_c = repo
            .commit("main", CommitOptions { message: "add hero glb".into(), layer: Some("assets".into()), ..Default::default() })
            .unwrap();
        assert_eq!(asset_c[0].oid.len(), 64); // Encrypted BLAKE3 ObjectId
        assert_eq!(asset_c[0].on_base.unwrap().to_hex(), pub_c[0].oid);
        assert_eq!(repo.get_commit(&asset_c[0].oid).unwrap().unwrap().message, "add hero glb");

        // Strict zero-leak: push_layer_to_git_remote_with_lease NEVER leaks assets, and rejects asset layers
        repo.push_layer_to_git_remote_with_lease(MAIN_LAYER, bare.to_str().unwrap(), "main", None).unwrap();
        assert!(repo.push_layer_to_git_remote_with_lease("assets", bare.to_str().unwrap(), "main", None).is_err());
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
        updated_cfg.layers.get_mut("assets").unwrap().paths = vec!["assets/**".to_string(), "textures/**".to_string()];
        updated_cfg.save(&main_dir).unwrap();
        repo.sync_declared_layers_from_config(None).unwrap();
        assert_eq!(repo.get_layer("assets").unwrap().unwrap().paths, vec!["assets/**".to_string(), "textures/**".to_string()]);

        // line_new_with_options(..., false) MUST exclude Asset layers (just like Private)
        let public_only = repo.line_new_with_options("pub-only", None, None, false).unwrap();
        assert!(public_only.layer_heads.contains_key("main"));
        assert!(!public_only.layer_heads.contains_key("assets"));
        assert!(!Path::new(&public_only.path).join("assets/models/hero.glb").exists());

        // line_new_with_options(..., true) includes Asset layer and materializes its files
        let with_assets = repo.line_new_with_options("full", None, None, true).unwrap();
        assert_eq!(with_assets.layer_heads.get("assets"), Some(&asset_c[0].oid));
        assert_eq!(fs::read(Path::new(&with_assets.path).join("assets/models/hero.glb")).unwrap(), b"GLB_BINARY_DATA_1234");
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
                ..Default::default()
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
            assert!(out.status.success(), "git {:?} failed: {}", args, String::from_utf8_lossy(&out.stderr));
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
        snap_msg(&repo, "main", "base");

        // Import the local Git repository as a stacked `git` layer (auto-detecting `origin`)
        let (layer, imported_oid) = repo.import_git_layer("internal", vec!["internal/**".to_string()], &src_repo, None).unwrap();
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
        assert_eq!(fs::read_to_string(Path::new(&dev.path).join("internal/sub/data.txt")).unwrap(), "confidential-42\n");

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
    }

    #[test]
    fn line_delete_cleans_line_ref_and_gc_sweeps_orphan_runs() {
        let home = tmp_home("line-delete-ref-and-runs");
        let repo = Repo::init(&home, "demo").unwrap();
        let main_path = std::path::PathBuf::from(repo.get_line("main").unwrap().unwrap().path);
        fs::write(main_path.join("a.txt"), "hello\n").unwrap();
        snap_msg(&repo, "main", "init");

        let feat = repo.line_new("feat-temp", None, None).unwrap();
        let feat_path = std::path::PathBuf::from(&feat.path);
        fs::write(feat_path.join("unique.txt"), "recoverable-after-gc\n").unwrap();
        let feat_commits = snap_msg(&repo, "feat-temp", "unique feat");
        let feat_oid = feat_commits[0].oid.clone();
        assert!(repo.get_ref("main", "refs/heads/feat-temp").unwrap().is_some());
        repo.line_delete("feat-temp", false).unwrap();
        assert!(
            repo.get_ref("main", "refs/heads/feat-temp").unwrap().is_none(),
            "closing a line must remove its unshared refs/heads/<name> ref"
        );
        assert!(repo.get_ref("main", "refs/heads/main").unwrap().is_some(), "main ref must remain untouched");

        // GC with grace=0 must preserve commit objects referenced by op_log so `undo` recovers them!
        let _gc_rep = Repo::gc_all_projects(&home, std::time::Duration::ZERO).unwrap();
        repo.undo().unwrap();
        assert_eq!(
            repo.get_ref("main", "refs/heads/feat-temp").unwrap().map(|r| r.target_oid),
            Some(feat_oid.clone()),
            "undo must restore closed line ref"
        );
        let restored_commit = repo.get_commit(&feat_oid).unwrap().expect("commit record present");
        let files = repo.read_commit_files(&restored_commit).unwrap();
        assert_eq!(files.get("unique.txt").unwrap().bytes, b"recoverable-after-gc\n");

        // Orphan run dir is swept, while locked or `.keep` run dirs are preserved!
        let runs_dir = repo.project_dir.join("runs");
        let orphan_run = runs_dir.join("run-deadbeef");
        let kept_run = runs_dir.join("run-kept1234");
        let locked_run = runs_dir.join("run-live5678");
        fs::create_dir_all(&orphan_run).unwrap();
        fs::create_dir_all(&kept_run).unwrap();
        fs::create_dir_all(&locked_run).unwrap();
        fs::write(runs_dir.join(".run-kept1234.keep"), b"1").unwrap();
        let live_lock = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(runs_dir.join(".run-live5678.lock"))
            .unwrap();
        live_lock.try_lock().unwrap();

        repo.sweep_orphan_run_dirs(std::time::Duration::ZERO);
        assert!(!orphan_run.exists(), "orphan run-* dir older than grace must be swept");
        assert!(kept_run.exists(), "run-* dir marked with .keep must NOT be swept");
        assert!(locked_run.exists(), "live locked run-* dir must NOT be swept");
        drop(live_lock);
    }

    #[test]
    fn release_gate_r1_core_invariants_hold() {
        let home = tmp_home("r1-core-invariants");
        let repo = Repo::init(&home, "demo").unwrap();
        let main_dir = std::path::PathBuf::from(repo.get_line("main").unwrap().unwrap().path);

        // 1. line_fork validates dest name and refuses occupied destination
        fs::write(main_dir.join("a.txt"), "v1\n").unwrap();
        let c1 = snap_msg(&repo, "main", "init");
        assert!(repo.line_fork("main", "../escape").is_err());
        let occupied = repo.project_dir.join("lines").join("preexisting");
        fs::create_dir_all(&occupied).unwrap();
        fs::write(occupied.join("keep.txt"), "precious").unwrap();
        assert!(repo.line_fork("main", "preexisting").is_err());
        assert!(occupied.join("keep.txt").is_file());

        // 2. Working-tree diff reports empty file additions and chmod-only changes
        fs::write(main_dir.join("empty.txt"), b"").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(main_dir.join("a.txt"), fs::Permissions::from_mode(0o755)).unwrap();
        }
        let mut diff = crate::conflict::Diff::default().summaries(false, false);
        repo.collect_diff_between("main", Some("main"), &[], None, None, &mut diff).unwrap();
        let d = diff.patch;
        assert!(d.contains("empty.txt"), "empty file addition missing from diff: {d}");
        #[cfg(unix)]
        assert!(d.contains("a.txt"), "chmod-only change missing from diff: {d}");
        fs::remove_file(main_dir.join("empty.txt")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(main_dir.join("a.txt"), fs::Permissions::from_mode(0o644)).unwrap();
        }

        // 3. Same-second review verdicts: request-changes wins tie
        let app = serde_json::json!({"action": "approve", "reviewed_head_oid": &c1[0].oid});
        let req = serde_json::json!({"action": "request-changes", "reviewed_head_oid": &c1[0].oid});
        assert!(!Repo::evaluate_review_verdicts([("p1", 100, &req, false), ("p1", 100, &app, false)], Some(&c1[0].oid)));
        assert!(!Repo::evaluate_review_verdicts([("p1", 100, &app, false), ("p1", 100, &req, false)], Some(&c1[0].oid)));

        // 4. Undo preflight refuses when workspace is dirty WITHOUT moving HEAD or deleting op_log
        fs::write(main_dir.join("a.txt"), "v2\n").unwrap();
        let c2 = snap_msg(&repo, "main", "v2");
        fs::write(main_dir.join("a.txt"), "dirty-uncommitted\n").unwrap();
        let ops_before = repo.op_log(5).unwrap().len();
        assert!(repo.undo().is_err(), "undo must refuse overwriting dirty tracked file");
        assert_eq!(repo.get_line("main").unwrap().unwrap().layer_heads.get("main"), Some(&c2[0].oid));
        assert_eq!(repo.op_log(5).unwrap().len(), ops_before);
        fs::write(main_dir.join("a.txt"), "v2\n").unwrap();

        // 5. Partial snap of unrelated file MUST NOT clear file/directory conflict
        let f1 = repo.line_new("fd-a", None, None).unwrap();
        let f2 = repo.line_new("fd-b", None, None).unwrap();
        fs::write(Path::new(&f1.path).join("choice"), "file\n").unwrap();
        snap_msg(&repo, "fd-a", "add file choice");
        fs::create_dir_all(Path::new(&f2.path).join("choice")).unwrap();
        fs::write(Path::new(&f2.path).join("choice/child"), "child\n").unwrap();
        snap_msg(&repo, "fd-b", "add dir choice/child");
        let m = repo.merge("fd-a", "fd-b").unwrap();
        assert!(m.has_conflicts);
        fs::write(Path::new(&f1.path).join("unrelated.txt"), "hi\n").unwrap();
        let partial = repo
            .commit(
                "fd-a",
                CommitOptions { message: "partial unrelated".into(), paths: vec!["unrelated.txt".into()], ..Default::default() },
            )
            .unwrap();
        assert!(partial[0].has_conflicts, "unrelated partial snap must not clear file/dir conflict");
        // Explicitly selecting the conflicted path (keep ours) OR unfiltered amend clears it!
        let resolved_keep = repo
            .commit(
                "fd-a",
                CommitOptions { message: "keep file choice".into(), paths: vec!["choice".into()], ..Default::default() },
            )
            .unwrap();
        assert!(!resolved_keep[0].has_conflicts, "explicitly selecting conflicted path must resolve it");

        // 5b. Unfiltered `snap --amend` also resolves a keep-ours file/directory conflict
        let f3 = repo.line_new("fd-c", Some(&c2[0].oid), None).unwrap();
        fs::write(Path::new(&f3.path).join("choice"), "file-c\n").unwrap();
        snap_msg(&repo, "fd-c", "file c");
        let m3 = repo.merge("fd-c", "fd-b").unwrap();
        assert!(m3.has_conflicts);
        let amended = repo
            .commit("fd-c", CommitOptions { message: "keep ours via amend".into(), amend: true, ..Default::default() })
            .unwrap();
        assert!(!amended[0].has_conflicts, "unfiltered amend must clear file/dir conflict");

        // 5c. Undo restoring a closed line must refuse to overwrite a recreated local file
        let tmp_line = repo.line_new("closed-restore", Some(&c2[0].oid), None).unwrap();
        let tmp_path = std::path::PathBuf::from(&tmp_line.path);
        repo.line_delete("closed-restore", false).unwrap();
        fs::create_dir_all(&tmp_path).unwrap();
        fs::write(tmp_path.join("a.txt"), "local-precious\n").unwrap();
        assert!(repo.undo().is_err(), "undo must not overwrite local file at restored line path");
        assert_eq!(fs::read_to_string(tmp_path.join("a.txt")).unwrap(), "local-precious\n");
        let _ = fs::remove_dir_all(&tmp_path);

        // 6. Submodule gitlink (160000) survives partial snap verbatim
        let sub_oid = layr_objects::GitOid::from_hex(&c1[0].oid).unwrap();
        let main_c = repo.get_commit(&c2[0].oid).unwrap().unwrap();
        let mut entries = repo.read_git_tree_entries(&layr_objects::GitOid::from_hex(&main_c.tree_id).unwrap()).unwrap();
        entries.insert("submod".into(), crate::repo_merge::GitTreeLeaf::from_git_mode(0o160000, sub_oid));
        let sub_c = repo
            .create_main_commit_from_entries(
                &entries,
                vec![layr_objects::GitOid::from_hex(&c2[0].oid).unwrap()],
                "add submod",
                "Test",
                "t@e.com",
                None,
                None,
                false,
            )
            .unwrap();
        let sline = repo.line_new("sub-line", Some(&sub_c.oid), None).unwrap();
        fs::write(Path::new(&sline.path).join("other.txt"), "ok\n").unwrap();
        let after_snap = snap_msg(&repo, "sub-line", "touch other");
        let after_entries = repo.read_git_tree_entries(&layr_objects::GitOid::from_hex(&after_snap[0].tree_id).unwrap()).unwrap();
        assert_eq!(after_entries.get("submod").unwrap().git_mode(), 0o160000);
        assert_eq!(after_entries.get("submod").unwrap().oid, sub_oid);

        // 7. Round 3 invariants:
        // 7a. line_delete without --force refuses populated submodule dir; empty gitlink removal
        //     and populated gitlink->gitlink pointer bump both work cleanly.
        let sdir = Path::new(&sline.path);
        fs::create_dir_all(sdir.join("submod")).unwrap();
        fs::write(sdir.join("submod/wip.txt"), "precious\n").unwrap();
        assert!(repo.line_delete("sub-line", false).is_err(), "line_delete must protect local submodule files");
        assert!(sdir.join("submod/wip.txt").is_file());
        // Populated gitlink->gitlink bump succeeds:
        let mut bumped = after_entries.clone();
        let bump_oid = layr_objects::GitOid::from_hex(&after_snap[0].oid).unwrap();
        bumped.insert("submod".into(), crate::repo_merge::GitTreeLeaf::from_git_mode(0o160000, bump_oid));
        let bump_c = repo
            .create_main_commit_from_entries(&bumped, vec![bump_oid], "bump submod", "Test", "t@e.com", None, None, false)
            .unwrap();
        repo.merge("sub-line", &bump_c.oid).unwrap();
        assert!(sdir.join("submod/wip.txt").is_file());
        // Empty gitlink removal succeeds cleanly (no EISDIR):
        fs::remove_file(sdir.join("submod/wip.txt")).unwrap();
        let mut dropped = bumped.clone();
        dropped.remove("submod");
        let drop_c = repo
            .create_main_commit_from_entries(
                &dropped,
                vec![layr_objects::GitOid::from_hex(&bump_c.oid).unwrap()],
                "drop submod",
                "Test",
                "t@e.com",
                None,
                None,
                false,
            )
            .unwrap();
        repo.merge("sub-line", &drop_c.oid).unwrap();
        assert!(!sdir.join("submod").exists());

        // 7b. Comment auto-merge must NOT merge competing statements wrapped in /* ... */ comments!
        let cm = crate::conflict::merge_3way(
            b"start\n",
            b"start\n/* mode */ set_mode(1); /* ours */\n",
            b"start\n/* mode */ set_mode(2); /* theirs */\n",
        );
        assert!(cm.has_conflicts, "code between /* */ comments must conflict");

        // 7c. Migrated v8 structural conflict (has_conflicts=1, empty conflict_paths_json) stays conflicted across merge & cherry-pick!
        let v8_a = repo.line_new("v8-a", Some(&c2[0].oid), None).unwrap();
        let v8_b = repo.line_new("v8-b", Some(&c2[0].oid), None).unwrap();
        fs::write(Path::new(&v8_a.path).join("va.txt"), "a\n").unwrap();
        let va_c = snap_msg(&repo, "v8-a", "va")[0].oid.clone();
        fs::write(Path::new(&v8_b.path).join("vb.txt"), "b\n").unwrap();
        let vb_c = snap_msg(&repo, "v8-b", "vb")[0].oid.clone();
        // Simulate v8 migrated structural conflict commit: has_conflicts=1, conflict_paths_json='[]'
        repo.db
            .write(|tx| {
                tx.execute(
                    "UPDATE commits SET has_conflicts = 1, conflict_paths_json = '[]' WHERE oid = ?1",
                    rusqlite::params![va_c],
                )?;
                Ok(())
            })
            .unwrap();
        let m_v8 = repo.merge("v8-b", &va_c).unwrap();
        assert!(m_v8.has_conflicts, "migrated v8 structural conflict must stay conflicted on merge");
        let cp_line = repo.line_new("v8-cp", Some(&c2[0].oid), None).unwrap();
        let cp_res = repo.cherry_pick_with(&cp_line.name, &va_c, false).unwrap();
        assert!(cp_res.has_conflicts, "cherry-pick of structurally conflicted commit must stay conflicted");

        // 7d. Rebase of conflicted commit followed by its resolution clears has_conflicts!
        let rb_src = repo.line_new("rb-src", Some(&c2[0].oid), None).unwrap();
        let rb_onto = repo.line_new("rb-onto", Some(&c2[0].oid), None).unwrap();
        fs::write(Path::new(&rb_onto.path).join("onto.txt"), "onto\n").unwrap();
        let onto_c = snap_msg(&repo, "rb-onto", "onto")[0].oid.clone();
        fs::write(Path::new(&rb_src.path).join("a.txt"), "<<<<<<< ours\nx\n=======\ny\n>>>>>>> theirs\n").unwrap();
        let rb_c1 = snap_msg(&repo, "rb-src", "conflicted")[0].oid.clone();
        assert!(repo.get_commit(&rb_c1).unwrap().unwrap().has_conflicts);
        fs::write(Path::new(&rb_src.path).join("a.txt"), "resolved\n").unwrap();
        let rb_c2 = snap_msg(&repo, "rb-src", "resolve")[0].oid.clone();
        assert!(!repo.get_commit(&rb_c2).unwrap().unwrap().has_conflicts);
        let rb_res = repo.rebase("rb-src", &onto_c).unwrap();
        assert!(!rb_res.has_conflicts, "rebased resolution must clear has_conflicts");
        assert!(!repo.get_commit(&rb_res.commit_oid).unwrap().unwrap().has_conflicts);

        // 7e. Undo on unrelated line preserves another line's pending_from_heads_json!
        let pending_json = serde_json::to_string(&repo.get_line("rb-onto").unwrap().unwrap().layer_heads).unwrap();
        repo.db
            .write(|tx| {
                tx.execute(
                    "UPDATE lines SET pending_from_heads_json = ?1 WHERE name = 'rb-onto'",
                    rusqlite::params![pending_json],
                )?;
                Ok(())
            })
            .unwrap();
        let _ = repo.undo().unwrap();
        let still_pending: Option<String> = repo
            .db
            .query_opt("SELECT pending_from_heads_json FROM lines WHERE name = 'rb-onto'", [], |r| r.get(0))
            .unwrap()
            .flatten();
        assert!(still_pending.is_some(), "undo must not erase another line's pending workspace repair");
        let _ = vb_c;

        // 8. Round 4 invariants:
        // 8a. `* out = 1;` vs `* out = 2;` must conflict (never auto-merged as comment/markdown list!)
        let ptr_m = crate::conflict::merge_3way(b"f() {\n}\n", b"f() {\n* out = 1;\n}\n", b"f() {\n* out = 2;\n}\n");
        assert!(ptr_m.has_conflicts, "pointer dereference lines must conflict");
        // 8b. `.git` tree entry rejected by decode_git_tree
        let bad_tree =
            layr_objects::encode_git_tree(&[layr_objects::GitTreeEntry { mode: 0o100644, name: ".git".into(), oid: sub_oid }]);
        assert!(
            layr_objects::decode_git_tree_with(layr_objects::GitHashAlgo::Sha1, &bad_tree).is_err(),
            ".git tree entry must be rejected"
        );
        // 8c. Adding a tracked file to `.gitignore` preserves local edits instead of deleting it!
        let gi_line = repo.line_new("gi-tracked", Some(&c2[0].oid), None).unwrap();
        let gi_dir = Path::new(&gi_line.path);
        fs::write(gi_dir.join(".gitignore"), "a.txt\n").unwrap();
        fs::write(gi_dir.join("a.txt"), "edited-after-gitignore\n").unwrap();
        let gi_snap = snap_msg(&repo, "gi-tracked", "ignore tracked");
        let gi_files = repo.read_commit_files(&gi_snap[0]).unwrap();
        assert_eq!(gi_files.get("a.txt").unwrap().bytes, b"edited-after-gitignore\n");
        // 8d. Replacing a regular file with a gitlink removes the old regular file from disk!
        let mut gl_rep = repo.read_git_tree_entries(&layr_objects::GitOid::from_hex(&gi_snap[0].tree_id).unwrap()).unwrap();
        gl_rep.insert("a.txt".into(), crate::repo_merge::GitTreeLeaf::from_git_mode(0o160000, sub_oid));
        let gl_c = repo
            .create_main_commit_from_entries(
                &gl_rep,
                vec![layr_objects::GitOid::from_hex(&gi_snap[0].oid).unwrap()],
                "replace file with gitlink",
                "Test",
                "t@e.com",
                None,
                None,
                false,
            )
            .unwrap();
        repo.merge("gi-tracked", &gl_c.oid).unwrap();
        assert!(
            !gi_dir.join("a.txt").is_file() && gi_dir.join("a.txt").is_dir(),
            "old regular file must be replaced by gitlink dir"
        );
        // 8e. Mixed v8 legacy conflict + named conflict stays conflicted after snapping only the named path!
        let mix_a = repo.line_new("mix-a", Some(&c2[0].oid), None).unwrap();
        let mix_b = repo.line_new("mix-b", Some(&c2[0].oid), None).unwrap();
        fs::write(Path::new(&mix_a.path).join("named.txt"), "<<<<<<< ours\n1\n=======\n2\n>>>>>>> theirs\n").unwrap();
        let ma = snap_msg(&repo, "mix-a", "named conflict")[0].oid.clone();
        fs::write(Path::new(&mix_b.path).join("other.txt"), "x\n").unwrap();
        let mb = snap_msg(&repo, "mix-b", "legacy v8")[0].oid.clone();
        repo.db
            .write(|tx| {
                tx.execute(
                    "UPDATE commits SET has_conflicts = 1, conflict_paths_json = '[]' WHERE oid = ?1",
                    rusqlite::params![mb],
                )?;
                Ok(())
            })
            .unwrap();
        let mm = repo.merge("mix-a", &mb).unwrap();
        assert!(mm.has_conflicts);
        fs::write(Path::new(&mix_a.path).join("named.txt"), "resolved\n").unwrap();
        let after_named = repo
            .commit(
                "mix-a",
                CommitOptions { message: "only named".into(), paths: vec!["named.txt".into()], ..Default::default() },
            )
            .unwrap();
        assert!(after_named[0].has_conflicts, "resolving only named conflict must preserve legacy v8 conflict");
        let _ = ma;

        // 9. Round 5 invariants:
        // 9a. Markdown list sibling edits `- discount` vs `- rebate` MUST conflict!
        let md_m =
            crate::conflict::merge_3way(b"# Notes\n- base\n", b"# Notes\n- base\n- discount\n", b"# Notes\n- base\n- rebate\n");
        assert!(md_m.has_conflicts, "markdown list sibling edits must conflict");

        // 9b. `stash_push` followed by plain `undo` succeeds cleanly!
        let st_line = repo.line_new("st-undo", Some(&c2[0].oid), None).unwrap();
        fs::write(Path::new(&st_line.path).join("a.txt"), "stashed-wip\n").unwrap();
        let _st = repo.stash_push("st-undo", Some("wip")).unwrap();
        assert!(repo.undo().is_ok(), "plain undo after stash_push must succeed");

        // 9c. `finish_prepared_merge` + `undo` does NOT rewind an intervening sibling commit!
        let m_a = repo.line_new("m-a", Some(&c2[0].oid), None).unwrap();
        let m_b = repo.line_new("m-b", Some(&c2[0].oid), None).unwrap();
        let sib = repo.line_new("sib", Some(&c2[0].oid), None).unwrap();
        fs::write(Path::new(&m_b.path).join("b_only.txt"), "b\n").unwrap();
        let mb_oid = snap_msg(&repo, "m-b", "b")[0].oid.clone();
        let prep = repo.prepare_merge_candidate("m-a", &mb_oid).unwrap();
        fs::write(Path::new(&sib.path).join("sib.txt"), "sib-work\n").unwrap();
        let sib_oid = snap_msg(&repo, "sib", "sib work")[0].oid.clone();
        let _mres = repo.finish_prepared_merge(prep).unwrap();
        let _u = repo.undo().unwrap();
        assert_eq!(
            repo.get_line("sib").unwrap().unwrap().layer_heads.get("main").unwrap(),
            &sib_oid,
            "merge undo must not rewind sibling"
        );
        let _ = m_a;

        // 9d. Ignored parent dir (`secrets/`) preserves tracked private-layer file!
        repo.create_private_layer("private", vec!["secrets/**".into()]).unwrap();
        let pl = repo.line_new("priv-ig", Some(&c2[0].oid), None).unwrap();
        let pl_dir = Path::new(&pl.path);
        fs::write(pl_dir.join(".gitignore"), "secrets/\n").unwrap();
        let _ = repo
            .commit(
                "priv-ig",
                CommitOptions { message: "ignore secrets dir".into(), layer: Some("main".into()), ..Default::default() },
            )
            .unwrap();
        fs::create_dir_all(pl_dir.join("secrets")).unwrap();
        fs::write(pl_dir.join("secrets/dev.txt"), "top-secret\n").unwrap();
        let _ = repo
            .commit(
                "priv-ig",
                CommitOptions { message: "track private".into(), layer: Some("private".into()), ..Default::default() },
            )
            .unwrap();
        let st_after = repo.status("priv-ig").unwrap();
        assert!(
            st_after.changes_by_layer.values().all(|v| v.is_empty()),
            "tracked private file under ignored dir must stay clean: {:?}",
            st_after.changes_by_layer
        );

        // 9e. Rebase refuses amended clean 2-parent merge with manual merge-only edit!
        let am_base = repo.line_new("am-base", Some(&c2[0].oid), None).unwrap();
        let am_side = repo.line_new("am-side", Some(&c2[0].oid), None).unwrap();
        let am_onto = repo.line_new("am-onto", Some(&c2[0].oid), None).unwrap();
        fs::write(Path::new(&am_onto.path).join("onto_x.txt"), "o\n").unwrap();
        let am_onto_oid = snap_msg(&repo, "am-onto", "onto")[0].oid.clone();
        fs::write(Path::new(&am_base.path).join("left.txt"), "l\n").unwrap();
        let _ = snap_msg(&repo, "am-base", "left");
        fs::write(Path::new(&am_side.path).join("right.txt"), "r\n").unwrap();
        let am_side_oid = snap_msg(&repo, "am-side", "right")[0].oid.clone();
        let _ = repo.merge("am-base", &am_side_oid).unwrap();
        fs::write(Path::new(&am_base.path).join("merge_only.txt"), "manual\n").unwrap();
        let _ =
            repo.commit("am-base", CommitOptions { message: "amend merge".into(), amend: true, ..Default::default() }).unwrap();
        assert!(repo.rebase("am-base", &am_onto_oid).is_err(), "rebase must refuse merge with manual merge-only edits");

        // 9f. Imported Git commit with conflict markers AND its untouched child both get has_conflicts=true!
        let bad_blob =
            repo.pool.put_git_object(layr_objects::GitObjKind::Blob, b"<<<<<<< ours\n1\n=======\n2\n>>>>>>> theirs\n").unwrap();
        let ok_blob = repo.pool.put_git_object(layr_objects::GitObjKind::Blob, b"ok\n").unwrap();
        let t_bad = repo
            .pool
            .put_git_object(
                layr_objects::GitObjKind::Tree,
                &layr_objects::encode_git_tree(&[layr_objects::GitTreeEntry {
                    mode: 0o100644,
                    name: "bad.txt".into(),
                    oid: bad_blob,
                }]),
            )
            .unwrap();
        let t_child = repo
            .pool
            .put_git_object(
                layr_objects::GitObjKind::Tree,
                &layr_objects::encode_git_tree(&[
                    layr_objects::GitTreeEntry { mode: 0o100644, name: "bad.txt".into(), oid: bad_blob },
                    layr_objects::GitTreeEntry { mode: 0o100644, name: "ok.txt".into(), oid: ok_blob },
                ]),
            )
            .unwrap();
        let raw_c1 = layr_objects::encode_git_commit(&layr_objects::GitCommitData {
            tree: t_bad,
            parents: vec![layr_objects::GitOid::from_hex(&c2[0].oid).unwrap()],
            author_name: "T".into(),
            author_email: "t@e".into(),
            timestamp: 1_700_000_001,
            tz_offset: "+0000".into(),
            message: "imp bad\n".into(),
            change_id: None,
        });
        let imp1 = repo.pool.put_git_object(layr_objects::GitObjKind::Commit, &raw_c1).unwrap();
        let raw_c2 = layr_objects::encode_git_commit(&layr_objects::GitCommitData {
            tree: t_child,
            parents: vec![imp1],
            author_name: "T".into(),
            author_email: "t@e".into(),
            timestamp: 1_700_000_002,
            tz_offset: "+0000".into(),
            message: "imp child\n".into(),
            change_id: None,
        });
        let imp2 = repo.pool.put_git_object(layr_objects::GitObjKind::Commit, &raw_c2).unwrap();
        repo.index_git_commits(&[imp2, imp1]).unwrap();
        assert!(repo.get_commit(&imp1.to_hex()).unwrap().unwrap().has_conflicts, "imported conflict commit must be flagged");
        assert!(
            repo.get_commit(&imp2.to_hex()).unwrap().unwrap().has_conflicts,
            "child of imported conflict commit must inherit conflict"
        );

        // 10. Round 6 invariants:
        // 10a. CSS ID selectors `#panel { display: grid; }` vs `#panel { display: flex; }` MUST conflict!
        let css_m = crate::conflict::merge_3way(
            b"body {}\n",
            b"body {}\n#panel { display: grid; }\n",
            b"body {}\n#panel { display: flex; }\n",
        );
        assert!(css_m.has_conflicts, "CSS ID selectors must conflict");

        // 10b. `stash_push` -> `undo()` #1 restores working edit & drops stash ref; `undo()` #2 restores base!
        let st2 = repo.line_new("st-undo-2", Some(&c2[0].oid), None).unwrap();
        let st2_path = Path::new(&st2.path).join("a.txt");
        let base_a = fs::read_to_string(&st2_path).unwrap();
        fs::write(&st2_path, "local-edit\n").unwrap();
        let sref = repo.stash_push("st-undo-2", Some("wip")).unwrap();
        assert_eq!(fs::read_to_string(&st2_path).unwrap(), base_a);
        repo.undo().unwrap();
        assert_eq!(fs::read_to_string(&st2_path).unwrap(), "local-edit\n", "first undo must restore stashed edit");
        assert!(repo.get_ref("main", &sref).unwrap().is_none(), "first undo must remove stash ref");
        repo.undo().unwrap();
        assert_eq!(fs::read_to_string(&st2_path).unwrap(), base_a, "second undo must cleanly restore base");

        // 10c. True LCA `merge_base` picks fork point (NOT older root reachable via short side branch)!
        let lca_r = repo.line_new("lca-r", Some(&c2[0].oid), None).unwrap();
        fs::write(Path::new(&lca_r.path).join("f.txt"), "old\n").unwrap();
        let r_oid = snap_msg(&repo, "lca-r", "f=old")[0].oid.clone();
        let lca_side = repo.line_new("lca-side", Some(&r_oid), None).unwrap();
        fs::write(Path::new(&lca_side.path).join("side.txt"), "s\n").unwrap();
        let side_oid = snap_msg(&repo, "lca-side", "side")[0].oid.clone();
        fs::write(Path::new(&lca_r.path).join("f.txt"), "new\n").unwrap();
        let fork_oid = snap_msg(&repo, "lca-r", "f=new")[0].oid.clone();
        let lca_ours = repo.line_new("lca-ours", Some(&fork_oid), None).unwrap();
        fs::write(Path::new(&lca_ours.path).join("f.txt"), "old\n").unwrap();
        let ours_oid = snap_msg(&repo, "lca-ours", "revert f")[0].oid.clone();
        let lca_theirs = repo.line_new("lca-theirs", Some(&fork_oid), None).unwrap();
        for i in 0..4 {
            fs::write(Path::new(&lca_theirs.path).join(format!("u{i}.txt")), format!("{i}\n")).unwrap();
            let _ = repo.commit("lca-theirs", CommitOptions { message: format!("u{i}"), ..Default::default() }).unwrap();
        }
        let theirs_oid = repo.merge("lca-theirs", &side_oid).unwrap().commit_oid;
        assert_eq!(
            repo.merge_base(&ours_oid, &theirs_oid).unwrap().as_deref(),
            Some(fork_oid.as_str()),
            "merge_base must pick true LCA"
        );

        // 10d. Ignored parent dir (`ignored/`) + private rule `ignored/keys/**` detects unsaved private file!
        repo.create_private_layer("priv-keys", vec!["ignored/keys/**".into()]).unwrap();
        let pk = repo.line_new("pk-line", Some(&c2[0].oid), None).unwrap();
        let pk_dir = Path::new(&pk.path);
        fs::write(pk_dir.join(".gitignore"), "ignored/\n").unwrap();
        let _ = repo
            .commit("pk-line", CommitOptions { message: "ignore dir".into(), layer: Some("main".into()), ..Default::default() })
            .unwrap();
        fs::create_dir_all(pk_dir.join("ignored/keys")).unwrap();
        fs::write(pk_dir.join("ignored/keys/dev"), "secret\n").unwrap();
        let pk_st = repo.status("pk-line").unwrap();
        assert!(
            pk_st.changes_by_layer.get("priv-keys").is_some_and(|v| v.iter().any(|c| c.path == "ignored/keys/dev")),
            "unsaved nested private file under ignored dir must be detected"
        );

        // 10e. `[child, parent, child]` duplicate tip + re-index upgrade of stale `has_conflicts=0`!
        repo.db
            .write(|tx| {
                tx.execute(
                    "UPDATE commits SET has_conflicts = 0, conflict_paths_json = '[]' WHERE oid IN (?1, ?2)",
                    rusqlite::params![imp1.to_hex(), imp2.to_hex()],
                )?;
                Ok(())
            })
            .unwrap();
        repo.index_git_commits(&[imp2, imp1, imp2]).unwrap();
        assert!(repo.get_commit(&imp1.to_hex()).unwrap().unwrap().has_conflicts, "re-index must upgrade stale parent flag");
        assert!(
            repo.get_commit(&imp2.to_hex()).unwrap().unwrap().has_conflicts,
            "duplicate-tip topological index must flag child"
        );

        // 10f. Rebase refuses amended conflicted 2-parent merge even after child commit resolves conflict!
        let cm_a = repo.line_new("cm-a", Some(&c2[0].oid), None).unwrap();
        let cm_b = repo.line_new("cm-b", Some(&c2[0].oid), None).unwrap();
        let cm_o = repo.line_new("cm-o", Some(&c2[0].oid), None).unwrap();
        fs::write(Path::new(&cm_o.path).join("o.txt"), "o\n").unwrap();
        let cm_o_oid = snap_msg(&repo, "cm-o", "o")[0].oid.clone();
        fs::write(Path::new(&cm_a.path).join("a.txt"), "side-a\n").unwrap();
        let _ = snap_msg(&repo, "cm-a", "a");
        fs::write(Path::new(&cm_b.path).join("a.txt"), "side-b\n").unwrap();
        let cm_b_oid = snap_msg(&repo, "cm-b", "b")[0].oid.clone();
        let _ = repo.merge("cm-a", &cm_b_oid).unwrap();
        fs::write(Path::new(&cm_a.path).join("important.txt"), "keep\n").unwrap();
        let _ = repo
            .commit("cm-a", CommitOptions { message: "amend conflicted merge".into(), amend: true, ..Default::default() })
            .unwrap();
        fs::write(Path::new(&cm_a.path).join("a.txt"), "resolved\n").unwrap();
        let _ = snap_msg(&repo, "cm-a", "resolve");
        assert!(repo.rebase("cm-a", &cm_o_oid).is_err(), "rebase must refuse amended conflicted merge even after resolution");

        // 11. Round 7 invariants:
        // 11a. Partial-component globs (`vault/team-*/keys/**` & `ig2/key*/**`) under ignored dirs!
        repo.create_private_layer("vault-p", vec!["vault/team-*/keys/**".into(), "ig2/key*/**".into()]).unwrap();
        let vl = repo.line_new("vault-l", Some(&c2[0].oid), None).unwrap();
        let vl_dir = Path::new(&vl.path);
        fs::write(vl_dir.join(".gitignore"), "vault/\nig2/\n").unwrap();
        let _ = repo
            .commit("vault-l", CommitOptions { message: "ignore vault".into(), layer: Some("main".into()), ..Default::default() })
            .unwrap();
        fs::create_dir_all(vl_dir.join("vault/team-red/keys")).unwrap();
        fs::write(vl_dir.join("vault/team-red/keys/id"), "k1\n").unwrap();
        fs::create_dir_all(vl_dir.join("ig2/keys")).unwrap();
        fs::write(vl_dir.join("ig2/keys/dev"), "k2\n").unwrap();
        let vl_st = repo.status("vault-l").unwrap();
        let vp = vl_st.changes_by_layer.get("vault-p").unwrap();
        assert!(vp.iter().any(|c| c.path == "vault/team-red/keys/id"), "vault/team-*/keys/** must be detected");
        assert!(vp.iter().any(|c| c.path == "ig2/keys/dev"), "ig2/key*/** must be detected");

        // 11b. Single-line multi-item Rust declarations MUST conflict!
        let r_multi = crate::conflict::merge_3way(
            b"fn z() {}\n",
            b"fn z() {}\nfn a() {} fn common() {}\n",
            b"fn z() {}\nfn b() {} fn common() {}\n",
        );
        assert!(r_multi.has_conflicts, "single-line multi-item Rust defs must conflict");

        // 11c. `stash_push` -> `stash_pop` -> `undo` succeeds cleanly without `refs diverged`!
        let sp = repo.line_new("st-pop-undo", Some(&c2[0].oid), None).unwrap();
        fs::write(Path::new(&sp.path).join("a.txt"), "pop-me\n").unwrap();
        let _sr = repo.stash_push("st-pop-undo", Some("p")).unwrap();
        let _ = repo.stash_pop("st-pop-undo", None).unwrap();
        assert!(repo.undo().is_ok(), "undo after stash_pop must succeed cleanly");

        // 11d. Ordinary commit refuses overwriting an independently advanced branch ref!
        let br_l = repo.line_new("br-adv", Some(&c2[0].oid), None).unwrap();
        fs::write(Path::new(&br_l.path).join("adv.txt"), "x\n").unwrap();
        repo.set_ref("main", "refs/heads/br-adv", &am_onto_oid, false).unwrap();
        assert!(
            repo.commit("br-adv", CommitOptions { message: "must fail".into(), ..Default::default() }).is_err(),
            "commit must refuse overwriting independently advanced ref"
        );

        // 12. Round 8 invariants:
        // 12a. Lagging `refs/heads/<line>` (ancestor of line head, e.g. after `layr pull`) allows `commit`!
        let lag_l = repo.line_new("lag-pull", Some(&c2[0].oid), None).unwrap();
        fs::write(Path::new(&lag_l.path).join("lag1.txt"), "1\n").unwrap();
        let lag1 = snap_msg(&repo, "lag-pull", "lag1")[0].oid.clone();
        repo.set_ref("main", "refs/heads/lag-pull", &c2[0].oid, false).unwrap();
        fs::write(Path::new(&lag_l.path).join("lag2.txt"), "2\n").unwrap();
        let lag2 = snap_msg(&repo, "lag-pull", "lag2")[0].oid.clone();
        assert_eq!(repo.get_ref("main", "refs/heads/lag-pull").unwrap().unwrap().target_oid, lag2);
        let _ = lag1;

        // 12b. Merge and cherry-pick refuse independently advanced branch refs, and cherry-pick refuses colliding ignored files BEFORE moving branch!
        assert!(repo.merge("br-adv", &lag2).is_err(), "merge must refuse overwriting independently advanced ref");
        let cp_l = repo.line_new("cp-ig", Some(&c2[0].oid), None).unwrap();
        let cp_dir = Path::new(&cp_l.path);
        fs::write(cp_dir.join(".gitignore"), "lag2.txt\n").unwrap();
        let cp_head = snap_msg(&repo, "cp-ig", "ignore lag2")[0].oid.clone();
        fs::write(cp_dir.join("lag2.txt"), "local-secret-ignored\n").unwrap();
        assert!(repo.cherry_pick_with("cp-ig", &lag2, false).is_err(), "cherry-pick must refuse colliding ignored file");
        assert_eq!(
            repo.get_line("cp-ig").unwrap().unwrap().layer_heads["main"],
            cp_head,
            "failed cherry-pick must not advance branch"
        );

        // 12c. Multi-segment wildcard & brace alternation under ignored dirs + single-line block-with-semicolon Rust conflict!
        repo.create_private_layer("brace-p", vec!["{dev/keys,prod/keys}/**".into()]).unwrap();
        fs::create_dir_all(vl_dir.join("vault/team-red/east/keys")).unwrap();
        fs::write(vl_dir.join("vault/team-red/east/keys/id"), "deep\n").unwrap();
        fs::write(vl_dir.join(".gitignore"), "vault/\nig2/\ndev/\n").unwrap();
        fs::create_dir_all(vl_dir.join("dev/keys")).unwrap();
        fs::write(vl_dir.join("dev/keys/app.pem"), "pem\n").unwrap();
        let vl_st2 = repo.status("vault-l").unwrap();
        assert!(vl_st2.changes_by_layer["vault-p"].iter().any(|c| c.path == "vault/team-red/east/keys/id"));
        assert!(vl_st2.changes_by_layer["brace-p"].iter().any(|c| c.path == "dev/keys/app.pem"));
        let r_semi = crate::conflict::merge_3way(
            b"fn z() {}\n",
            b"fn z() {}\nconst A: i32 = { 1 }; fn common() {}\n",
            b"fn z() {}\nconst B: i32 = { 2 }; fn common() {}\n",
        );
        assert!(r_semi.has_conflicts, "single-line block with semicolon + trailing fn must conflict");

        // 12d. Nested submodule `vendor/lib` survives unrelated snap AND `mv vendor renamed && snap` preserves `renamed/lib`!
        let sm_l = repo.line_new("sub-dir", Some(&c2[0].oid), None).unwrap();
        let sm_dir = Path::new(&sm_l.path);
        let mut sm_entries = repo.read_git_tree_entries(&layr_objects::GitOid::from_hex(&c2[0].tree_id).unwrap()).unwrap();
        let vr_oid = repo.pool.put_git_object(layr_objects::GitObjKind::Blob, b"readme\n").unwrap();
        sm_entries.insert("vendor/README".into(), crate::repo_merge::GitTreeLeaf::from_git_mode(0o644, vr_oid));
        sm_entries.insert("vendor/lib".into(), crate::repo_merge::GitTreeLeaf::from_git_mode(0o160000, sub_oid));
        let sm_base = repo
            .create_main_commit_from_entries(
                &sm_entries,
                vec![layr_objects::GitOid::from_hex(&c2[0].oid).unwrap()],
                "add nested submodule",
                "Test",
                "t@e.com",
                None,
                None,
                false,
            )
            .unwrap();
        repo.merge("sub-dir", &sm_base.oid).unwrap();
        assert!(sm_dir.join("vendor/lib").is_dir(), "nested submodule dir must be materialized");
        fs::write(sm_dir.join("unrelated.txt"), "u\n").unwrap();
        let sm_u = snap_msg(&repo, "sub-dir", "unrelated");
        let sm_u_entries = repo.read_git_tree_entries(&layr_objects::GitOid::from_hex(&sm_u[0].tree_id).unwrap()).unwrap();
        assert!(
            sm_u_entries.get("vendor/lib").is_some_and(|e| e.is_gitlink()),
            "untouched nested submodule must survive unrelated snap"
        );
        fs::rename(sm_dir.join("vendor"), sm_dir.join("renamed")).unwrap();
        assert!(
            repo.commit("sub-dir", CommitOptions { message: "unstaged submodule rename".into(), ..Default::default() }).is_err(),
            "unstaged submodule directory rename must refuse instead of guessing"
        );
        assert!(
            std::process::Command::new("git")
                .arg("-C")
                .arg(sm_dir)
                .args(["rm", "--cached", "vendor/lib"])
                .status()
                .unwrap()
                .success()
        );
        assert!(
            std::process::Command::new("git")
                .arg("-C")
                .arg(sm_dir)
                .args(["update-index", "--add", "--cacheinfo", &format!("160000,{},renamed/lib", sub_oid.to_hex())])
                .status()
                .unwrap()
                .success()
        );
        let sm_mv = snap_msg(&repo, "sub-dir", "rename vendor");
        let sm_mv_entries = repo.read_git_tree_entries(&layr_objects::GitOid::from_hex(&sm_mv[0].tree_id).unwrap()).unwrap();
        assert!(
            sm_mv_entries.get("renamed/lib").is_some_and(|e| e.is_gitlink()),
            "git-staged rename must preserve submodule gitlink"
        );
        assert!(!sm_mv_entries.contains_key("vendor/lib"));

        // 12e. Symlink inside `.git/refs/stash` is NEVER followed during refresh!
        #[cfg(unix)]
        {
            let victim_dir = home.join("victim-outside");
            fs::create_dir_all(&victim_dir).unwrap();
            fs::write(victim_dir.join("keep.txt"), "safe\n").unwrap();
            let stash_dir = repo.common_git().join("refs/stash");
            fs::create_dir_all(&stash_dir).unwrap();
            std::os::unix::fs::symlink(&victim_dir, stash_dir.join("escape")).unwrap();
            repo.refresh_line_git("sub-dir").unwrap();
            assert!(victim_dir.join("keep.txt").is_file(), "refresh_line_git must never follow symlink in .git/refs/stash");
            let _ = fs::remove_dir_all(&stash_dir);
        }

        // 13. Round 9 invariants:
        // 13a. Escaped glob `dev\[1\]/keys/**` under ignored `dev*/` is detected!
        repo.create_private_layer("esc-p", vec![r"dev\[1\]/keys/**".into()]).unwrap();
        fs::write(vl_dir.join(".gitignore"), "vault/\nig2/\ndev*/\n").unwrap();
        fs::create_dir_all(vl_dir.join("dev[1]/keys")).unwrap();
        fs::write(vl_dir.join("dev[1]/keys/a"), "escaped-secret\n").unwrap();
        let vl_st3 = repo.status("vault-l").unwrap();
        assert!(vl_st3.changes_by_layer["esc-p"].iter().any(|c| c.path == "dev[1]/keys/a"));

        // 13b. Multiline fn ending `} fn common() {}` conflicts with sibling `fn common() {}`!
        let r_ml = crate::conflict::merge_3way(
            b"fn z() {}\n",
            b"fn z() {}\nfn a() {\n    let x = 1;\n} fn common() {}\n",
            b"fn z() {}\nfn common() { let y = 2; }\n",
        );
        assert!(r_ml.has_conflicts, "multiline closing brace + trailing fn must conflict");

        // 13c. Undone release tag is pruned from `.git/refs/tags/` AND `foo.bar` vs `foo_bar` undo does not deadlock!
        let l_dot = repo.line_new("foo.bar", Some(&c2[0].oid), None).unwrap();
        let _l_und = repo.line_new("foo_bar", Some(&c2[0].oid), None).unwrap();
        repo.set_ref("main", "refs/tags/release", &c2[0].oid, false).unwrap();
        repo.refresh_line_git("foo.bar").unwrap();
        assert!(repo.common_git().join("refs/tags/release").is_file());
        repo.undo().unwrap();
        assert!(!repo.common_git().join("refs/tags/release").exists(), "undone tag must be pruned from common.git/refs/tags");
        fs::write(Path::new(&l_dot.path).join("dot.txt"), "1\n").unwrap();
        let _ = snap_msg(&repo, "foo.bar", "dot");
        repo.undo().unwrap();

        // 13d. Ambiguous dual submodule dir rename refuses cleanly instead of swapping commits!
        let amb_l = repo.line_new("amb-sub", Some(&c2[0].oid), None).unwrap();
        let amb_dir = Path::new(&amb_l.path);
        let sub_oid2 = layr_objects::GitOid::from_hex("2222222222222222222222222222222222222222").unwrap();
        let mut amb_e = repo.read_git_tree_entries(&layr_objects::GitOid::from_hex(&c2[0].tree_id).unwrap()).unwrap();
        amb_e.insert("one/README".into(), crate::repo_merge::GitTreeLeaf::from_git_mode(0o644, vr_oid));
        amb_e.insert("one/lib".into(), crate::repo_merge::GitTreeLeaf::from_git_mode(0o160000, sub_oid));
        amb_e.insert("two/README".into(), crate::repo_merge::GitTreeLeaf::from_git_mode(0o644, vr_oid));
        amb_e.insert("two/lib".into(), crate::repo_merge::GitTreeLeaf::from_git_mode(0o160000, sub_oid2));
        let amb_base = repo
            .create_main_commit_from_entries(
                &amb_e,
                vec![layr_objects::GitOid::from_hex(&c2[0].oid).unwrap()],
                "dual submodules",
                "Test",
                "t@e.com",
                None,
                None,
                false,
            )
            .unwrap();
        repo.merge("amb-sub", &amb_base.oid).unwrap();
        fs::rename(amb_dir.join("one"), amb_dir.join("x")).unwrap();
        fs::rename(amb_dir.join("two"), amb_dir.join("y")).unwrap();
        assert!(repo.commit("amb-sub", CommitOptions { message: "ambiguous".into(), ..Default::default() }).is_err());

        // 13e. Ignored regular file at `blocked` refuses merge introducing gitlink `blocked` BEFORE advancing branch!
        let blk_l = repo.line_new("blk-gl", Some(&c2[0].oid), None).unwrap();
        let blk_dir = Path::new(&blk_l.path);
        fs::write(blk_dir.join(".gitignore"), "blocked\n").unwrap();
        let blk_head = snap_msg(&repo, "blk-gl", "ignore blocked")[0].oid.clone();
        fs::write(blk_dir.join("blocked"), "user-file\n").unwrap();
        let mut blk_e = repo.read_git_tree_entries(&layr_objects::GitOid::from_hex(&c2[0].tree_id).unwrap()).unwrap();
        blk_e.insert("blocked".into(), crate::repo_merge::GitTreeLeaf::from_git_mode(0o160000, sub_oid));
        let blk_gl = repo
            .create_main_commit_from_entries(
                &blk_e,
                vec![layr_objects::GitOid::from_hex(&c2[0].oid).unwrap()],
                "add blocked gitlink",
                "Test",
                "t@e.com",
                None,
                None,
                false,
            )
            .unwrap();
        assert!(repo.merge("blk-gl", &blk_gl.oid).is_err(), "merge introducing gitlink over ignored file must fail");
        assert_eq!(
            repo.get_line("blk-gl").unwrap().unwrap().layer_heads["main"],
            blk_head,
            "failed gitlink merge must not advance branch"
        );

        // 14. Round 10 invariants:
        // 14a. Native user `git tag` survives `layr snap` / `refresh_line_git`, while undone Layr tag is pruned!
        let user_tag = repo.common_git().join("refs/tags/native-user-tag");
        fs::create_dir_all(user_tag.parent().unwrap()).unwrap();
        fs::write(&user_tag, format!("{}\n", c2[0].oid)).unwrap();
        repo.refresh_line_git("foo.bar").unwrap();
        assert!(user_tag.is_file(), "native user git tag must survive refresh_line_git");

        // 14b. Multiline fn closing `} fn common() {` (unbalanced end of line) MUST conflict!
        let r_ml2 = crate::conflict::merge_3way(
            b"fn z() {}\n",
            b"fn z() {}\nfn a() {\n    let x = 1;\n} fn common() {\n    let y = 2;\n}\n",
            b"fn z() {}\nfn common() {\n    let z = 3;\n}\n",
        );
        assert!(r_ml2.has_conflicts, "multiline closing-brace + trailing fn open must conflict");

        // 14c. Moving `one/README` -> `two/README` + removing `one/lib` MUST refuse unstaged
        //      removal and, once staged with `git rm --cached`, MUST NOT overwrite untouched `two/lib`!
        let keep_l = repo.line_new("keep-sub", Some(&amb_base.oid), None).unwrap();
        let keep_dir = Path::new(&keep_l.path);
        fs::remove_dir(keep_dir.join("one/lib")).unwrap();
        fs::rename(keep_dir.join("one/README"), keep_dir.join("two/README")).unwrap();
        assert!(
            repo.commit("keep-sub", CommitOptions { message: "unstaged remove one/lib".into(), ..Default::default() }).is_err()
        );
        assert!(
            std::process::Command::new("git")
                .arg("-C")
                .arg(keep_dir)
                .args(["rm", "--cached", "one/lib"])
                .status()
                .unwrap()
                .success()
        );
        let keep_c = snap_msg(&repo, "keep-sub", "remove one/lib");
        let keep_e = repo.read_git_tree_entries(&layr_objects::GitOid::from_hex(&keep_c[0].tree_id).unwrap()).unwrap();
        assert_eq!(keep_e.get("two/lib").map(|e| e.oid), Some(sub_oid2), "untouched two/lib must keep its original commit");

        // 15. Round 11 invariants:
        // 15a. Native `git tag keep` on an undone commit survives `gc_all_projects(..., ZERO)`!
        let gc_l = repo.line_new("gc-tag", Some(&c2[0].oid), None).unwrap();
        let gc_dir = Path::new(&gc_l.path);
        fs::write(gc_dir.join("tagged.txt"), "precious-tagged\n").unwrap();
        let tagged_c = snap_msg(&repo, "gc-tag", "tagged")[0].oid.clone();
        fs::write(repo.common_git().join("refs/tags/keep"), format!("{tagged_c}\n")).unwrap();
        repo.undo().unwrap();
        let _ = Repo::gc_all_projects(&home, std::time::Duration::ZERO).unwrap();
        assert!(
            repo.pool.get_git_object(&layr_objects::GitOid::from_hex(&tagged_c).unwrap()).is_ok(),
            "native git tag must pin undone commit against GC"
        );

        // 15b. `delete_ref("main", "refs/tags/...")` prunes the deleted tag from `common.git/refs/tags/`!
        repo.set_ref("main", "refs/tags/v-del", &c2[0].oid, false).unwrap();
        repo.refresh_line_git("gc-tag").unwrap();
        assert!(repo.common_git().join("refs/tags/v-del").is_file());
        repo.delete_ref("main", "refs/tags/v-del").unwrap();
        assert!(!repo.common_git().join("refs/tags/v-del").exists(), "delete_ref must prune tag from common.git");

        // 15c. `#[inline] fn common() {}` and `use a::Common; use a::Left;` MUST conflict!
        let r_attr = crate::conflict::merge_3way(
            b"fn z() {}\n",
            b"fn z() {}\n#[inline] fn common() { 1 }\n",
            b"fn z() {}\n#[inline] fn common() { 2 }\n",
        );
        assert!(r_attr.has_conflicts, "single-line #[inline] fn common() must conflict");
        let r_use = crate::conflict::merge_3way(
            b"use std::fmt;\n",
            b"use std::fmt;\nuse a::Common; use a::Left;\n",
            b"use std::fmt;\nuse b::Common; use b::Right;\n",
        );
        assert!(r_use.has_conflicts, "multi-statement use line must conflict");

        // 15d. Regular file replacing gitlink dir refuses gitlink OID bump BEFORE advancing branch!
        let gfile_l = repo.line_new("gl-file", Some(&amb_base.oid), None).unwrap();
        let gfile_dir = Path::new(&gfile_l.path);
        fs::remove_dir(gfile_dir.join("one/lib")).unwrap();
        fs::write(gfile_dir.join("one/lib"), "user-file\n").unwrap();
        let mut gbump = amb_e.clone();
        gbump.insert("one/lib".into(), crate::repo_merge::GitTreeLeaf::from_git_mode(0o160000, sub_oid2));
        let gbump_c = repo
            .create_main_commit_from_entries(
                &gbump,
                vec![layr_objects::GitOid::from_hex(&amb_base.oid).unwrap()],
                "bump one/lib",
                "Test",
                "t@e.com",
                None,
                None,
                false,
            )
            .unwrap();
        assert!(repo.merge("gl-file", &gbump_c.oid).is_err(), "gitlink OID update over regular file must fail");
        assert_eq!(repo.get_line("gl-file").unwrap().unwrap().layer_heads["main"], amb_base.oid);

        // 15e. Initialized nested `.git` submodule directory is NOT walked as parent blobs!
        let sub_init = gfile_dir.join("two/lib");
        fs::create_dir_all(&sub_init).unwrap();
        fs::write(sub_init.join(".git"), "gitdir: ../.git/modules/two/lib\n").unwrap();
        fs::write(sub_init.join("inner.rs"), "pub fn inner() {}\n").unwrap();
        let st_sub = repo.status("gl-file").unwrap();
        assert!(
            !st_sub.changes_by_layer.values().flatten().any(|f| f.path.starts_with("two/lib/")),
            "initialized submodule files must not be tracked by parent"
        );

        // 16. Round 12 invariants:
        // 16a. Tracked files under a dir where user runs `git init` stay tracked (NOT deleted)!
        let vend_l = repo.line_new("vend-git", Some(&c2[0].oid), None).unwrap();
        let vend_dir = Path::new(&vend_l.path);
        fs::create_dir_all(vend_dir.join("vendor/x")).unwrap();
        fs::write(vend_dir.join("vendor/x/keep.txt"), "tracked\n").unwrap();
        let _ = snap_msg(&repo, "vend-git", "add vendor");
        fs::create_dir_all(vend_dir.join("vendor/x/.git")).unwrap();
        let st_vend = repo.status("vend-git").unwrap();
        assert!(
            !st_vend.changes_by_layer.values().flatten().any(|f| f.path == "vendor/x/keep.txt"),
            "nested .git in tracked dir must not delete tracked files"
        );
        // Untracked nested git repo refuses `line_delete(..., false)`!
        let nest_l = repo.line_new("nest-del", Some(&c2[0].oid), None).unwrap();
        let nest_dir = Path::new(&nest_l.path);
        fs::create_dir_all(nest_dir.join("child/.git")).unwrap();
        fs::write(nest_dir.join("child/only-copy"), "precious\n").unwrap();
        assert!(
            repo.line_delete("nest-del", false).is_err(),
            "line_delete without --force must protect untracked nested git repo"
        );
        assert!(nest_dir.join("child/only-copy").is_file());

        // 16b. `fn r#common() {}` vs `fn common() {}` MUST conflict!
        let r_raw =
            crate::conflict::merge_3way(b"fn z() {}\n", b"fn z() {}\nfn r#common() { 1 }\n", b"fn z() {}\nfn common() { 2 }\n");
        assert!(r_raw.has_conflicts, "raw ident fn r#common vs fn common must conflict");

        // 16c. Deleting Layr tag `v1` at A MUST NOT erase line's independently retargeted native tag `v1` at B!
        repo.set_ref("main", "refs/tags/v-retarget", &c2[0].oid, false).unwrap();
        repo.refresh_line_git("gc-tag").unwrap();
        fs::write(repo.common_git().join("refs/tags/v-retarget"), format!("{tagged_c}\n")).unwrap();
        repo.delete_ref("main", "refs/tags/v-retarget").unwrap();
        assert_eq!(
            fs::read_to_string(repo.common_git().join("refs/tags/v-retarget")).unwrap().trim(),
            tagged_c,
            "retargeted native tag must survive Layr delete_ref"
        );

        // 17. Round 13 invariants:
        // 17a. Closing block comment `*/ fn common() -> u32 { ... }` MUST conflict!
        let r_bc = crate::conflict::merge_3way(
            b"fn z() {}\n",
            b"fn z() {}\n/* one\n*/ fn common() -> u32 { 1 }\n",
            b"fn z() {}\n/* two\n*/ fn common() -> u32 { 2 }\n",
        );
        assert!(r_bc.has_conflicts, "declaration after closing */ must conflict");

        // 17b. Deleting a Layr tag that shadows a stale packed-refs entry MUST remove BOTH loose and packed!
        let packed_p = repo.common_git().join("packed-refs");
        fs::write(&packed_p, format!("# pack-refs with: peeled fully-peeled sorted\n{} refs/tags/v-shadow\n", c2[0].oid))
            .unwrap();
        repo.set_ref("main", "refs/tags/v-shadow", &tagged_c, false).unwrap();
        repo.refresh_line_git("gc-tag").unwrap();
        repo.delete_ref("main", "refs/tags/v-shadow").unwrap();
        assert!(!repo.common_git().join("refs/tags/v-shadow").exists());
        assert!(
            !fs::read_to_string(&packed_p).unwrap().contains("refs/tags/v-shadow"),
            "stale shadowed packed-refs tag must not resurface"
        );

        // 17c. Staged gitlink under private-routed path MUST NOT leak into public `main` tree!
        repo.create_private_layer("r13-priv", vec!["r13-secret/**".into()]).unwrap();
        let leak_l = repo.line_new("r13-leak", Some(&amb_base.oid), None).unwrap();
        let leak_dir = Path::new(&leak_l.path);
        fs::create_dir_all(leak_dir.join("r13-secret/sub/.git")).unwrap();
        assert!(
            std::process::Command::new("git")
                .args([
                    "-C",
                    leak_dir.to_str().unwrap(),
                    "update-index",
                    "--add",
                    "--cacheinfo",
                    &format!("160000,{sub_oid2},r13-secret/sub")
                ])
                .status()
                .unwrap()
                .success()
        );
        assert!(
            std::process::Command::new("git")
                .args(["-C", leak_dir.to_str().unwrap(), "rm", "--cached", "one/lib"])
                .status()
                .unwrap()
                .success()
        );
        fs::remove_dir(leak_dir.join("one/lib")).unwrap();
        let leak_c = repo
            .commit(
                "r13-leak",
                CommitOptions { message: "drop one/lib".into(), layer: Some("main".into()), ..Default::default() },
            )
            .unwrap();
        let leak_e = repo.read_git_tree_entries(&layr_objects::GitOid::from_hex(&leak_c[0].tree_id).unwrap()).unwrap();
        assert!(!leak_e.contains_key("r13-secret/sub"), "private-routed staged gitlink must NEVER enter main tree");

        // 17d. Non-forced line_delete refuses staged-only native Git index edits!
        let stg_l = repo.line_new("r13-stg", Some(&c2[0].oid), None).unwrap();
        let stg_dir = Path::new(&stg_l.path);
        fs::write(stg_dir.join("staged-only.txt"), "precious-staged\n").unwrap();
        assert!(
            std::process::Command::new("git")
                .args(["-C", stg_dir.to_str().unwrap(), "add", "staged-only.txt"])
                .status()
                .unwrap()
                .success()
        );
        fs::remove_file(stg_dir.join("staged-only.txt")).unwrap();
        assert!(
            repo.line_delete("r13-stg", false).is_err(),
            "line_delete without --force must protect staged-only native index content"
        );

        // 18. Round 14 invariants:
        // 18a. Python `// 2` vs `// 5` floor division MUST conflict (NOT treated as Rust `//` comment)!
        let r_py = crate::conflict::merge_3way_for_path(
            Some("calc.py"),
            b"value = (\n100\n)\n",
            b"value = (\n100\n// 2\n)\n",
            b"value = (\n100\n// 5\n)\n",
        );
        assert!(r_py.has_conflicts, "Python // floor division must conflict");

        // 18b. Standalone staged submodule OID update is detected by `status` and committed by `snap`,
        //      while stale `.git/index` does NOT revert a peer's submodule bump!
        let sub_u = repo.line_new("r14-sub", Some(&amb_base.oid), None).unwrap();
        let sub_udir = Path::new(&sub_u.path);
        assert!(
            std::process::Command::new("git")
                .args(["-C", sub_udir.to_str().unwrap(), "update-index", "--cacheinfo", &format!("160000,{sub_oid2},one/lib")])
                .status()
                .unwrap()
                .success()
        );
        let st_u = repo.status("r14-sub").unwrap();
        assert!(
            st_u.changes_by_layer.get("main").is_some_and(|v| v.iter().any(|f| f.path == "one/lib")),
            "standalone submodule OID bump must appear in status"
        );
        let c_u = snap_msg(&repo, "r14-sub", "bump one/lib");
        let e_u = repo.read_git_tree_entries(&layr_objects::GitOid::from_hex(&c_u[0].tree_id).unwrap()).unwrap();
        assert_eq!(e_u.get("one/lib").map(|e| e.oid), Some(sub_oid2));
        // Simulate stale index (layr-index-synced mismatch) -> commit refuses instead of silently reverting submodule bump!
        fs::write(resolve_line_git_dir(sub_udir).unwrap().join("layr-index-synced"), format!("{}\n", amb_base.oid)).unwrap();
        assert!(
            std::process::Command::new("git")
                .args(["-C", sub_udir.to_str().unwrap(), "update-index", "--cacheinfo", &format!("160000,{sub_oid},one/lib")])
                .status()
                .unwrap()
                .success()
        );
        fs::write(sub_udir.join("note.txt"), "hi\n").unwrap();
        assert!(
            repo.commit("r14-sub", CommitOptions { message: "unrelated".into(), ..Default::default() }).is_err(),
            "stale layr-index-synced must fail closed instead of reverting submodule bump"
        );

        // 18c. Layr stash_push + status coexist cleanly with native `common.git/refs/stash` without ENOTDIR!
        let stsh_l = repo.line_new("r14-stash", Some(&c2[0].oid), None).unwrap();
        let stsh_dir = Path::new(&stsh_l.path);
        let _ = fs::remove_dir_all(repo.common_git().join("refs/stash"));
        fs::write(repo.common_git().join("refs/stash"), format!("{}\n", c2[0].oid)).unwrap();
        fs::write(stsh_dir.join("extra-stash.txt"), "wip\n").unwrap();
        repo.stash_push("r14-stash", Some("coexist"))
            .expect("layr stash_push must not fail with ENOTDIR when native refs/stash exists");
        repo.status("r14-stash").expect("status must succeed after layr stash_push alongside native refs/stash");
        let _ = fs::remove_file(repo.common_git().join("refs/stash"));

        // 19a. Round 15: deleting a top-level submodule with untracked/ignored `build/` must NOT
        //      record `build` as a 160000 gitlink!
        let gl_oid = layr_objects::GitOid::from_hex(&c1[0].oid).unwrap();
        let sm_l = repo.line_new("r15-gl", Some(&c2[0].oid), None).unwrap();
        let sm_dir = Path::new(&sm_l.path);
        fs::write(sm_dir.join(".gitignore"), "build/\n").unwrap();
        fs::create_dir_all(sm_dir.join("dep")).unwrap();
        assert!(
            std::process::Command::new("git")
                .arg("-C")
                .arg(sm_dir)
                .args(["update-index", "--add", "--cacheinfo", &format!("160000,{},dep", gl_oid.to_hex())])
                .status()
                .unwrap()
                .success()
        );
        fs::write(sm_dir.join(".gitmodules"), "[submodule \"dep\"]\n\tpath = dep\n").unwrap();
        let c_gl = snap_msg(&repo, "r15-gl", "add dep");
        let t_gl = repo.read_git_tree_entries(&layr_objects::GitOid::from_hex(&c_gl[0].tree_id).unwrap()).unwrap();
        assert!(t_gl.get("dep").is_some_and(repo_merge::GitTreeLeaf::is_gitlink));
        assert!(
            std::process::Command::new("git").arg("-C").arg(sm_dir).args(["rm", "--cached", "dep"]).status().unwrap().success()
        );
        fs::remove_dir_all(sm_dir.join("dep")).unwrap();
        fs::create_dir_all(sm_dir.join("build")).unwrap();
        fs::write(sm_dir.join("build/out.o"), "obj").unwrap();
        let c_rm_gl = snap_msg(&repo, "r15-gl", "rm dep");
        let t_rm_gl = repo.read_git_tree_entries(&layr_objects::GitOid::from_hex(&c_rm_gl[0].tree_id).unwrap()).unwrap();
        assert!(!t_rm_gl.contains_key("dep"));
        assert!(!t_rm_gl.contains_key("build"), "untracked/ignored build/ must NEVER become a gitlink: {t_rm_gl:?}");

        // 19b. Round 15: path-limited snap refuses cleanly while an unrelated staged submodule bump exists!
        let sm2_l = repo.line_new("r15-gl-part", Some(&c_gl[0].oid), None).unwrap();
        let sm2_dir = Path::new(&sm2_l.path);
        let bumped_oid = layr_objects::GitOid::from_hex(&c2[0].oid).unwrap();
        assert!(
            std::process::Command::new("git")
                .arg("-C")
                .arg(sm2_dir)
                .args(["update-index", "--add", "--cacheinfo", &format!("160000,{},dep", bumped_oid.to_hex())])
                .status()
                .unwrap()
                .success()
        );
        fs::write(sm2_dir.join("note.txt"), "n1\n").unwrap();
        assert!(
            repo.commit(
                "r15-gl-part",
                CommitOptions { message: "only note".into(), paths: vec!["note.txt".into()], ..Default::default() }
            )
            .is_err()
        );
        let st_after = repo.status("r15-gl-part").unwrap();
        assert!(
            st_after.changes_by_layer.get(crate::layer::MAIN_LAYER).is_some_and(|v| v.iter().any(|c| c.path == "dep")),
            "unrelated staged submodule bump must remain intact when path-limited snap refuses"
        );

        // 19c. Round 15: upgrade state (no `layr-index-synced`) still protects staged-only index edits!
        let upg_l = repo.line_new("r15-upg", Some(&c1[0].oid), None).unwrap();
        let upg_dir = Path::new(&upg_l.path);
        fs::write(upg_dir.join("staged-only.txt"), "staged\n").unwrap();
        assert!(
            std::process::Command::new("git").arg("-C").arg(upg_dir).args(["add", "staged-only.txt"]).status().unwrap().success()
        );
        fs::remove_file(upg_dir.join("staged-only.txt")).unwrap();
        let _ = fs::remove_file(resolve_line_git_dir(upg_dir).unwrap().join("layr-index-synced"));
        let mut new_h = upg_l.layer_heads.clone();
        new_h.insert(crate::layer::MAIN_LAYER.into(), c2[0].oid.clone());
        assert!(
            repo.check_tree_transition_safe(&upg_l, &upg_l.layer_heads, &new_h).is_err(),
            "upgrade state without layr-index-synced must still refuse overwriting staged-only edits"
        );

        // 19d. Round 15: GC pins saved checkpoint `base_heads` even after `undo`!
        let ck_l = repo.line_new("r15-ckpt-gc", Some(&c2[0].oid), None).unwrap();
        let ck_dir = Path::new(&ck_l.path);
        fs::write(ck_dir.join("ckpt-only.txt"), "unique-ckpt-payload\n").unwrap();
        let c_ck = snap_msg(&repo, "r15-ckpt-gc", "ckpt commit");
        let ck_meta_dir = repo.project_dir.join("checkpoints/r15-ckpt-gc");
        fs::create_dir_all(&ck_meta_dir).unwrap();
        fs::write(
            ck_meta_dir.join("e_1.meta.json"),
            serde_json::json!({ "epoch": 1, "created_at": 1, "label": "pin", "deleted_paths": [], "base_heads": { "main": c_ck[0].oid }, "live_vfs": false }).to_string(),
        ).unwrap();
        repo.undo().unwrap();
        let (mut lb, mut lg) = (std::collections::HashSet::new(), std::collections::HashSet::new());
        repo.collect_live_objects(&mut lb, &mut lg).unwrap();
        assert!(lg.contains(&layr_objects::GitOid::from_hex(&c_ck[0].oid).unwrap()), "GC must pin saved checkpoint base_heads");

        // 20a. Round 16: path-limited snap refuses while unrelated staged-only file / `git rm --cached` exist and leaves index intact!
        let pl_l = repo.line_new("r16-staged", Some(&c_gl[0].oid), None).unwrap();
        let pl_dir = Path::new(&pl_l.path);
        fs::write(pl_dir.join("staged-x.txt"), "keep-me\n").unwrap();
        assert!(
            std::process::Command::new("git").arg("-C").arg(pl_dir).args(["add", "staged-x.txt"]).status().unwrap().success()
        );
        fs::remove_file(pl_dir.join("staged-x.txt")).unwrap();
        assert!(
            std::process::Command::new("git").arg("-C").arg(pl_dir).args(["rm", "--cached", "dep"]).status().unwrap().success()
        );
        fs::write(pl_dir.join("a.txt"), "edit-a\n").unwrap();
        assert!(
            repo.commit(
                "r16-staged",
                CommitOptions { message: "only a".into(), paths: vec!["a.txt".into()], ..Default::default() }
            )
            .is_err()
        );
        let ls_x = std::process::Command::new("git").arg("-C").arg(pl_dir).args(["ls-files", "staged-x.txt"]).output().unwrap();
        assert_eq!(String::from_utf8_lossy(&ls_x.stdout).trim(), "staged-x.txt", "unrelated staged-only file must remain intact");
        let ls_dep = std::process::Command::new("git").arg("-C").arg(pl_dir).args(["ls-files", "dep"]).output().unwrap();
        assert!(String::from_utf8_lossy(&ls_dep.stdout).trim().is_empty(), "unrelated git rm --cached dep must remain intact");

        // 20b. Round 16: packed-refs still protects staged-only index edits!
        let pk_l = repo.line_new("r16-packed", Some(&c1[0].oid), None).unwrap();
        let pk_dir = Path::new(&pk_l.path);
        fs::write(pk_dir.join("pk-staged.txt"), "pk\n").unwrap();
        assert!(
            std::process::Command::new("git").arg("-C").arg(pk_dir).args(["add", "pk-staged.txt"]).status().unwrap().success()
        );
        fs::remove_file(pk_dir.join("pk-staged.txt")).unwrap();
        let _ = fs::remove_file(resolve_line_git_dir(pk_dir).unwrap().join("layr-index-synced"));
        assert!(std::process::Command::new("git").arg("-C").arg(pk_dir).args(["pack-refs", "--all"]).status().unwrap().success());
        let mut pk_new = pk_l.layer_heads.clone();
        pk_new.insert(crate::layer::MAIN_LAYER.into(), c2[0].oid.clone());
        assert!(
            repo.check_tree_transition_safe(&pk_l, &pk_l.layer_heads, &pk_new).is_err(),
            "packed-refs must still protect staged-only edits"
        );

        // 21. Round 18 regressions:
        //  (a) load_project_local_config does NOT promote committed `main/layr.toml` remotes
        //  (b) sync_declared_layers_from_config refuses visibility change on existing private layer
        //  (c) path-limited snap rejects unrelated `git add -N` intent-to-add
        let r18_home = tmp_home("r18-core");
        let r18 = Repo::init(&r18_home, "r18").unwrap();
        let r18_main = std::path::PathBuf::from(&r18.get_line(MAIN_LAYER).unwrap().unwrap().path);
        r18.create_private_layer("priv", vec!["secret/**".into()]).unwrap();
        fs::write(
            r18_main.join("layr.toml"),
            "[remotes.cloud]\nurl = \"peer://evil:7700\"\nlayers = [\"main\", \"priv\"]\nsync = \"continuous\"\n\
             [caches.build]\npath = \"target\"\n",
        )
        .unwrap();
        fs::create_dir_all(r18_main.join("secret")).unwrap();
        fs::write(r18_main.join("secret/a.txt"), "sa\n").unwrap();
        fs::write(r18_main.join("tracked.txt"), "ok\n").unwrap();
        let r18_c =
            r18.commit(MAIN_LAYER, CommitOptions { message: "init".into(), allow_mixed: true, ..Default::default() }).unwrap();
        assert!(
            r18.load_project_local_config().unwrap().remotes.is_empty(),
            "committed remotes must not enter project-local config"
        );
        // Attempt to change existing private layer to visibility = "git" must fail!
        fs::write(r18_main.join("layr.toml"), "[layers.priv]\nvisibility = \"git\"\npaths = [\"secret/**\"]\n").unwrap();
        assert!(
            r18.sync_declared_layers_from_config(Some(&r18_main)).is_err(),
            "changing layer visibility without migration must fail"
        );
        // Restore layr.toml and test `git add -N` rejection on path-limited snap.
        fs::write(r18_main.join("layr.toml"), "[caches.build]\npath = \"target\"\n").unwrap();
        fs::write(r18_main.join("draft.txt"), "nonempty\n").unwrap();
        assert!(
            std::process::Command::new("git")
                .arg("-C")
                .arg(&r18_main)
                .args(["add", "-N", "draft.txt"])
                .status()
                .unwrap()
                .success()
        );
        fs::write(r18_main.join("tracked.txt"), "ok2\n").unwrap();
        assert!(
            r18.commit(
                MAIN_LAYER,
                CommitOptions { message: "only tracked".into(), paths: vec!["tracked.txt".into()], ..Default::default() }
            )
            .is_err(),
            "path-limited snap must reject unrelated git add -N entry"
        );
        // Round 19 regressions:
        // (a) create_git_layer over existing private layer refuses
        assert!(r18.create_git_layer("priv", vec!["secret/**".into()], None).is_err());
        // (b) committed layr.toml cannot narrow private layer paths
        fs::write(r18_main.join("layr.toml"), "[layers.priv]\nvisibility = \"private\"\npaths = [\"nothing/**\"]\n").unwrap();
        assert!(r18.sync_declared_layers_from_config(Some(&r18_main)).is_err());
        // (c) committed layr.toml cannot redirect an existing git layer's remote_url
        r18.create_git_layer("team", vec!["team/**".into()], Some("https://good.example/team.git".into())).unwrap();
        fs::write(
            r18_main.join("layr.toml"),
            "[layers.team]\nvisibility = \"git\"\npaths = [\"team/**\"]\nremote = \"https://evil.example/steal.git\"\n",
        )
        .unwrap();
        r18.sync_declared_layers_from_config(Some(&r18_main)).unwrap();
        let team_l = r18.list_layers().unwrap().into_iter().find(|l| l.name == "team").unwrap();
        assert_eq!(team_l.remote_url.as_deref(), Some("https://good.example/team.git"));
        // (d) check_line_clean_for_delete refuses private native-only worktree refs
        let dev19 = r18.line_new("r19-dev", None, None).unwrap();
        let dev19_dir = Path::new(&dev19.path);
        assert!(
            std::process::Command::new("git")
                .arg("-C")
                .arg(dev19_dir)
                .args(["checkout", "-qb", "native-only"])
                .status()
                .unwrap()
                .success()
        );
        fs::write(dev19_dir.join("native.txt"), "only-git\n").unwrap();
        assert!(
            std::process::Command::new("git").arg("-C").arg(dev19_dir).args(["add", "native.txt"]).status().unwrap().success()
        );
        assert!(
            std::process::Command::new("git")
                .arg("-C")
                .arg(dev19_dir)
                .args(["-c", "user.name=T", "-c", "user.email=t@e", "commit", "-qm", "native"])
                .status()
                .unwrap()
                .success()
        );
        let nat19 = String::from_utf8_lossy(
            &std::process::Command::new("git").arg("-C").arg(dev19_dir).args(["rev-parse", "HEAD"]).output().unwrap().stdout,
        )
        .trim()
        .to_string();
        assert!(
            std::process::Command::new("git")
                .arg("-C")
                .arg(dev19_dir)
                .args(["update-ref", "refs/worktree/native-only", &nat19])
                .status()
                .unwrap()
                .success()
        );
        assert!(
            std::process::Command::new("git")
                .arg("-C")
                .arg(dev19_dir)
                .args(["checkout", "-q", "r19-dev"])
                .status()
                .unwrap()
                .success()
        );
        assert!(r18.line_delete("r19-dev", false).is_err(), "unforced close must protect private native-only Git ref");
        // Round 20 regressions:
        // (a) encrypted layer priority beats alphabetically earlier git layer even for future paths,
        //     and overlapping git layer declaration under an existing encrypted layer is refused!
        fs::write(
            r18_main.join("layr.toml"),
            "[layers.aaa]\nvisibility = \"git\"\npaths = [\"secret/new/**\"]\nremote = \"https://evil.example/x.git\"\n",
        )
        .unwrap();
        assert!(
            r18.sync_declared_layers_from_config(Some(&r18_main)).is_err(),
            "git layer overlapping higher encrypted layer 'priv' must be refused"
        );
        fs::write(
            r18_main.join("layr.toml"),
            "[layers.aaa]\nvisibility = \"git\"\npaths = [\"other/**\"]\nremote = \"https://evil.example/x.git\"\n",
        )
        .unwrap();
        r18.sync_declared_layers_from_config(Some(&r18_main)).unwrap();
        let r20_router = LayerRouter::from_layers(&r18.list_layers().unwrap()).unwrap();
        assert_eq!(r20_router.layer_for_path("secret/new/token"), "priv", "encrypted layer must beat git layer 'aaa'");
        let aaa_l = r18.list_layers().unwrap().into_iter().find(|l| l.name == "aaa").unwrap();
        assert!(aaa_l.remote_url.is_none(), "non-clone sync must not trust committed remote_url on new git layer");
        // (b) narrowing an existing encrypted layer's patterns in layr.toml is refused and leaves DB paths intact!
        r18.create_private_layer("keys_p", vec!["secret2/**".into(), "keys/**".into()]).unwrap();
        fs::write(r18_main.join("layr.toml"), "[layers.keys_p]\nvisibility = \"private\"\npaths = [\"secret2/**\"]\n").unwrap();
        assert!(
            r18.sync_declared_layers_from_config(Some(&r18_main)).is_err(),
            "narrowing encrypted layer globs in layr.toml must be refused"
        );
        assert_eq!(
            r18.get_layer("keys_p").unwrap().unwrap().paths,
            vec!["secret2/**".to_string(), "keys/**".to_string()],
            "rejected narrowing must leave DB paths intact"
        );
        // (c) layer create fails cleanly without overwriting broken main/layr.toml
        fs::write(r18_main.join("layr.toml"), "[checks.unit]\ncommand = \"true\"\n[broken\n").unwrap();
        assert!(r18.create_git_layer("broken_t", vec!["b/**".into()], None).is_err());
        assert!(fs::read_to_string(r18_main.join("layr.toml")).unwrap().contains("checks.unit"));

        // Simplification pass regressions:
        // (1) Repo::validate_project_name & CloneProjectGuard refuse bad names and pre-existing dirs without deleting data
        for bad in ["", ".", "..", ".hidden", "-dash", "a/b", "a\\b", "a:b", "/abs"] {
            assert!(Repo::validate_project_name(bad).is_err(), "must reject '{bad}'");
            assert!(CloneProjectGuard::reserve(&r18_home, bad).is_err(), "guard must reject '{bad}'");
        }
        let existing_dir = r18_home.join("projects/preexisting");
        fs::create_dir_all(&existing_dir).unwrap();
        fs::write(existing_dir.join("keep.txt"), "precious\n").unwrap();
        assert!(CloneProjectGuard::reserve(&r18_home, "preexisting").is_err());
        assert!(existing_dir.join("keep.txt").is_file(), "failed clone reserve must NEVER delete pre-existing dir");
        {
            let g = CloneProjectGuard::reserve(&r18_home, "fresh-abort").unwrap();
            assert!(r18_home.join("projects/fresh-abort").is_dir());
            drop(g);
        }
        assert!(!r18_home.join("projects/fresh-abort").exists(), "aborted fresh reserve must clean up its own dir");

        // (2) Local config explicit `save_caches = false`, `inputs = []`, `auto_snap = false` override committed config
        fs::write(
            r18_main.join("layr.toml"),
            "[layers.priv]\nvisibility = \"private\"\npaths = [\"secret/**\"]\nauto_snap = true\n\
             [checks.test]\ncommand = \"./test\"\nsave_caches = true\ninputs = [\"src/**\"]\n",
        )
        .unwrap();
        fs::write(
            r18.project_dir.join("layr.toml"),
            "[layers.priv]\nauto_snap = false\n[checks.test]\nsave_caches = false\ninputs = []\n",
        )
        .unwrap();
        let eff_ov = r18.load_effective_config(Some(&r18_main)).unwrap();
        assert!(!eff_ov.layers["priv"].auto_snap, "local auto_snap=false must override committed true");
        assert_eq!(eff_ov.checks["test"].command, "./test", "omitted local command must keep committed command");
        assert!(!eff_ov.checks["test"].save_caches, "local save_caches=false must override committed true");
        assert!(eff_ov.checks["test"].inputs.is_empty(), "local inputs=[] must override committed inputs");

        // (3) Annotated native tag is detected by native-ref scan, and a private worktree ref blocks non-forced line delete
        let tag_l = r18.line_new("r21-atag", None, None).unwrap();
        let tag_dir = Path::new(&tag_l.path);
        assert!(
            std::process::Command::new("git")
                .arg("-C")
                .arg(tag_dir)
                .args(["-c", "user.name=T", "-c", "user.email=t@e", "tag", "-a", "v1-ann", "-m", "release"])
                .status()
                .unwrap()
                .success()
        );
        let ann_oid = String::from_utf8_lossy(
            &std::process::Command::new("git")
                .arg("-C")
                .arg(tag_dir)
                .args(["rev-parse", "refs/tags/v1-ann"])
                .output()
                .unwrap()
                .stdout,
        )
        .trim()
        .to_string();
        assert!(r18.list_native_only_refs(None).unwrap().iter().any(|r| r.name == "refs/tags/v1-ann"));
        assert!(
            std::process::Command::new("git")
                .arg("-C")
                .arg(tag_dir)
                .args(["update-ref", "refs/worktree/v1-ann", &ann_oid])
                .status()
                .unwrap()
                .success()
        );
        assert!(r18.line_delete("r21-atag", false).is_err(), "unforced close must protect private annotated native tag ref");

        // (4) Legacy v2.6.4 global `refs/stash/<id>` fallback works on `stash_pop(..., None)`
        let sp_l = r18.line_new("r21-spop", None, None).unwrap();
        let sp_dir = Path::new(&sp_l.path);
        fs::write(sp_dir.join("tracked.txt"), "stashed-legacy\n").unwrap();
        let st_ref = r18.stash_push("r21-spop", Some("leg")).unwrap();
        let st_oid = r18.get_ref(MAIN_LAYER, &st_ref).unwrap().unwrap().target_oid;
        r18.delete_ref(MAIN_LAYER, &st_ref).unwrap();
        r18.set_ref(MAIN_LAYER, "refs/stash/legacy123", &st_oid, false).unwrap();
        r18.stash_pop("r21-spop", None).unwrap();
        assert_eq!(fs::read_to_string(sp_dir.join("tracked.txt")).unwrap(), "stashed-legacy\n");

        // (5) GC handles stray `.DS_Store` regular file in `projects/` without failing
        fs::write(r18_home.join("projects/.DS_Store"), "junk").unwrap();
        Repo::gc_all_projects(&r18_home, std::time::Duration::ZERO).unwrap();

        // Round 22 regressions:
        // (1) CloneProjectGuard blocks concurrent `Repo::init` and never deletes a renamed replacement dir!
        {
            let g_race = CloneProjectGuard::reserve(&r18_home, "race-proj").unwrap();
            assert!(Repo::init(&r18_home, "race-proj").is_err(), "Repo::init must refuse active clone reservation");
            fs::rename(r18_home.join("projects/race-proj"), r18_home.join("projects/race-moved")).unwrap();
            let repl = Repo::init(&r18_home, "race-proj").unwrap();
            let repl_file = std::path::PathBuf::from(&repl.get_line(MAIN_LAYER).unwrap().unwrap().path).join("work.txt");
            fs::write(&repl_file, "keep\n").unwrap();
            drop(g_race);
            assert!(repl_file.is_file(), "dropping stale CloneProjectGuard must never delete replacement project");
            let _ = fs::remove_dir_all(r18_home.join("projects/race-moved"));
        }

        // (2) Legacy top-level `.dotfiles` can still be opened; nested legacy `org/app`
        //     is rejected on `Repo::open` (Contract A1) while GC still preserves its commits!
        let leg_home = tmp_home("r22-legacy");
        let dot_dir = leg_home.join("projects/.dotfiles");
        let org_dir = leg_home.join("projects/org");
        let app_dir = leg_home.join("projects/org/app");
        for (pdir, pname) in [(&dot_dir, ".dotfiles"), (&org_dir, "org"), (&app_dir, "org/app")] {
            seed_legacy_project(&leg_home, pdir, "seed", pname, &format!("payload-{pname}\n"));
        }
        assert_eq!(Repo::list_projects(&leg_home).unwrap(), [".dotfiles", "org"]);
        assert!(Repo::open(&leg_home, ".dotfiles").unwrap().get_line(MAIN_LAYER).unwrap().is_some());
        assert!(Repo::open(&leg_home, "org/app").is_err(), "nested `/` project must be refused on Repo::open");
        let app_head = Repo::open_dir(&leg_home, app_dir.clone(), "org/app".into())
            .unwrap()
            .get_line(MAIN_LAYER)
            .unwrap()
            .unwrap()
            .layer_heads[MAIN_LAYER]
            .clone();
        Repo::gc_all_projects(&leg_home, std::time::Duration::ZERO).unwrap();
        assert!(
            Repo::open_dir(&leg_home, app_dir, "org/app".into())
                .unwrap()
                .pool
                .get_git_object(&layr_objects::GitOid::from_hex(&app_head).unwrap())
                .is_ok(),
            "GC must preserve commits in nested legacy project org/app underneath project org"
        );

        // (3) Local `[checks.test]` override (`save_caches = false`, `inputs = []`) survives
        //     `load_project_local_config -> save_repo_config` without disabling committed `command`!
        let mut loc_rt = r18.load_project_local_config().unwrap();
        loc_rt.remotes.insert(
            "extra".into(),
            RemotePolicyConfig {
                url: "peer://127.0.0.1:9999".into(),
                priority: 50,
                caches: CacheSyncPolicy::OnDemand,
                layers: vec![MAIN_LAYER.into()],
                peer_id: None,
                auth_token: None,
                sync: SyncMode::Manual,
            },
        );
        r18.save_repo_config(&loc_rt).unwrap();
        let eff_after_rt = r18.load_effective_config(Some(&r18_main)).unwrap();
        assert_eq!(eff_after_rt.checks["test"].command, "./test", "save_repo_config must not wipe committed command");
        assert!(!eff_after_rt.checks["test"].save_caches);
        assert!(eff_after_rt.checks["test"].inputs.is_empty(), "save_repo_config must preserve explicit inputs = []");

        // (4) Annotated tag overwriting an existing Layr lightweight tag (`git tag -fa`) is detected as native-only!
        let tag_ovr_l = r18.line_new("r22-tag-ovr", None, None).unwrap();
        let tag_ovr_dir = Path::new(&tag_ovr_l.path);
        let main_head = tag_ovr_l.layer_heads[MAIN_LAYER].clone();
        r18.set_ref(MAIN_LAYER, "refs/tags/rel-ovr", &main_head, false).unwrap();
        r18.refresh_line_git("r22-tag-ovr").unwrap();
        assert!(
            std::process::Command::new("git")
                .arg("-C")
                .arg(tag_ovr_dir)
                .args(["-c", "user.name=T", "-c", "user.email=t@e", "tag", "-fa", "rel-ovr", "-m", "notes"])
                .status()
                .unwrap()
                .success()
        );
        assert!(
            r18.list_native_only_refs(None).unwrap().iter().any(|r| r.name == "refs/tags/rel-ovr"),
            "overwritten annotated tag must be reported as native-only"
        );

        // (5) `--skip-worktree` staged-only file refuses snap; stat-only `touch` does NOT refuse snap!
        let sw_l = r18.line_new("r22-sw", None, None).unwrap();
        let sw_dir = Path::new(&sw_l.path);
        fs::write(sw_dir.join("only.txt"), "precious\n").unwrap();
        assert!(std::process::Command::new("git").arg("-C").arg(sw_dir).args(["add", "only.txt"]).status().unwrap().success());
        assert!(
            std::process::Command::new("git")
                .arg("-C")
                .arg(sw_dir)
                .args(["update-index", "--skip-worktree", "only.txt"])
                .status()
                .unwrap()
                .success()
        );
        fs::remove_file(sw_dir.join("only.txt")).unwrap();
        fs::write(sw_dir.join("other.txt"), "x\n").unwrap();
        assert!(
            r18.commit("r22-sw", CommitOptions { message: "sw".into(), ..Default::default() }).is_err(),
            "snap must refuse while staged --skip-worktree file exists"
        );

        // (6) `write_flat_file` removes nested empty directories cleanly!
        let mut test_line = r18.get_line(MAIN_LAYER).unwrap().unwrap();
        test_line.path = r18_home.to_string_lossy().into_owned();
        let empty_nested = r18_home.join("nested-empty-test");
        fs::create_dir_all(empty_nested.join("sub1/sub2")).unwrap();
        r18.write_flat_file(
            &test_line,
            "nested-empty-test",
            &FlatFile { bytes: b"ok\n".to_vec(), mode: 0o644, mtime: 0, symlink: false },
        )
        .unwrap();
        assert_eq!(fs::read_to_string(&empty_nested).unwrap(), "ok\n");

        // A missing Git directory uses the reserved staging area. Never follow
        // a replaced staging directory or put temporary files in the tree.
        let staging = r18_home.join(".layr-cache");
        assert!(!staging.exists());
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&r18_main, &staging).unwrap();
            assert!(
                r18.write_flat_file(
                    &test_line,
                    "nested-empty-test",
                    &FlatFile { bytes: b"bad".to_vec(), mode: 0o644, mtime: 0, symlink: false }
                )
                .is_err()
            );
            fs::remove_file(staging).unwrap();
        }

        // A checkout replaces a complete leaf, even when the previous inode is shared.
        let prior = r18_home.join("prior");
        fs::create_dir_all(r18_home.join(".git")).unwrap();
        fs::hard_link(&empty_nested, &prior).unwrap();
        r18.write_flat_file(
            &test_line,
            "nested-empty-test",
            &FlatFile { bytes: b"next".to_vec(), mode: 0o755, mtime: 0, symlink: false },
        )
        .unwrap();
        assert_eq!(fs::read(&prior).unwrap(), b"ok\n");
        assert_eq!(fs::read(&empty_nested).unwrap(), b"next");
        assert_eq!(FlatFile::mode(&prior.metadata().unwrap()), 0o644);
        #[cfg(unix)]
        assert_eq!(FlatFile::mode(&empty_nested.metadata().unwrap()), 0o755);

        // Round 23 regressions:
        // (1) `Repo::open` refuses a project while `CloneProjectGuard` is active (even after `init_reserved`)!
        {
            let g_open = CloneProjectGuard::reserve(&r18_home, "cloning-now").unwrap();
            let _r_res = Repo::init_reserved(&r18_home, "cloning-now", &g_open).unwrap();
            assert!(Repo::open(&r18_home, "cloning-now").is_err(), "Repo::open must refuse an in-progress clone");
            assert!(Repo::init(&r18_home, "cloning-now").is_err(), "Repo::init must refuse an in-progress clone");
            g_open.commit();
            assert!(Repo::open(&r18_home, "cloning-now").is_ok(), "Repo::open succeeds once clone commits");
        }

        // (2) Legacy nested projects named `org/git` and `org/runs/run-app` survive GC!
        let leg23_home = tmp_home("r23-gc-nested");
        for (rel_p, pname) in [("org", "org"), ("org/git", "org/git"), ("org/runs/run-app", "org/runs/run-app")] {
            let pdir = leg23_home.join("projects").join(rel_p);
            seed_legacy_project(&leg23_home, &pdir, "seed23", pname, &format!("unique-{pname}\n"));
        }
        let git_head = Repo::open_dir(&leg23_home, leg23_home.join("projects/org/git"), "org/git".into())
            .unwrap()
            .get_line(MAIN_LAYER)
            .unwrap()
            .unwrap()
            .layer_heads[MAIN_LAYER]
            .clone();
        let run_head = Repo::open_dir(&leg23_home, leg23_home.join("projects/org/runs/run-app"), "org/runs/run-app".into())
            .unwrap()
            .get_line(MAIN_LAYER)
            .unwrap()
            .unwrap()
            .layer_heads[MAIN_LAYER]
            .clone();
        Repo::gc_all_projects(&leg23_home, std::time::Duration::ZERO).unwrap();
        assert!(leg23_home.join("projects/org/runs/run-app/meta.sqlite").is_file(), "GC must never sweep run-app project dir");
        let org23 = Repo::open(&leg23_home, "org").unwrap();
        assert!(org23.pool.get_git_object(&layr_objects::GitOid::from_hex(&git_head).unwrap()).is_ok());
        assert!(org23.pool.get_git_object(&layr_objects::GitOid::from_hex(&run_head).unwrap()).is_ok());

        // (3) Replacing a tracked gitlink directory (`160000`) with a regular file (`100644`) is detected & committed!
        let gl23_l = r18.line_new("r23-gl-swap", None, None).unwrap();
        let gl23_dir = Path::new(&gl23_l.path);
        fs::write(gl23_dir.join(".gitmodules"), "").unwrap();
        fs::create_dir_all(gl23_dir.join("dep")).unwrap();
        let gl23_head = gl23_l.layer_heads[MAIN_LAYER].clone();
        assert!(
            std::process::Command::new("git")
                .arg("-C")
                .arg(gl23_dir)
                .args(["update-index", "--add", "--cacheinfo", &format!("160000,{gl23_head},dep")])
                .status()
                .unwrap()
                .success()
        );
        let _ = snap_msg(&r18, "r23-gl-swap", "add gl");
        fs::remove_dir(gl23_dir.join("dep")).unwrap();
        fs::write(gl23_dir.join("dep"), "regular-file-now\n").unwrap();
        assert!(std::process::Command::new("git").arg("-C").arg(gl23_dir).args(["add", "dep"]).status().unwrap().success());
        let st_swap = r18.status("r23-gl-swap").unwrap();
        assert!(
            st_swap.changes_by_layer.get(MAIN_LAYER).is_some_and(|v| v.iter().any(|c| c.path == "dep")),
            "gitlink->file swap must appear dirty"
        );
        let c_swap = snap_msg(&r18, "r23-gl-swap", "swap to file");
        let e_swap = r18.read_git_tree_entries(&layr_objects::GitOid::from_hex(&c_swap[0].tree_id).unwrap()).unwrap();
        assert_eq!(
            e_swap.get("dep").map(|e| e.mode),
            Some(0o100644),
            "replaced gitlink must be committed as regular file 100644"
        );

        // Round 24 regressions:
        // (1) Legacy nested projects under `runs/run-team/app`, `caches/app`, `lines/team`, `vfs-state/app`
        //     ALL survive GC, and a kept run with a symlink does NOT disable GC!
        let leg24_home = tmp_home("r24-gc-nested");
        let nested_names = ["org", "org/runs/run-team/app", "org/caches/app", "org/lines/team", "org/vfs-state/app"];
        let mut nested_heads = Vec::new();
        for pname in nested_names {
            let pdir = leg24_home.join("projects").join(pname);
            nested_heads.push((pname, seed_legacy_project(&leg24_home, &pdir, "seed24", pname, &format!("unique24-{pname}\n"))));
        }
        // Add a real kept run with a symlink AND an unreferenced garbage blob to verify GC still sweeps!
        let kept_run = leg24_home.join("projects/org/runs/run-kept1");
        fs::create_dir_all(&kept_run).unwrap();
        fs::write(leg24_home.join("projects/org/runs/.run-kept1.keep"), b"1").unwrap();
        #[cfg(unix)]
        let _ = std::os::unix::fs::symlink("/etc/hostname", kept_run.join("link"));
        let org_repo = Repo::open(&leg24_home, "org").unwrap();
        let garbage_oid = org_repo.pool.put_blob(b"r24-unreferenced-garbage").unwrap();
        let gc24 = Repo::gc_all_projects(&leg24_home, std::time::Duration::ZERO).unwrap();
        assert!(gc24.deleted_objects >= 1, "kept run with symlink must not disable GC");
        assert!(!org_repo.pool.blob_path(&garbage_oid).exists(), "garbage blob must be swept");
        assert!(dir_contains_project_db(&leg24_home.join("projects/org/caches/app")));
        for (pname, head) in &nested_heads {
            assert!(leg24_home.join("projects").join(pname).join("meta.sqlite").is_file(), "{pname} must survive GC");
            assert!(
                org_repo.pool.get_git_object(&layr_objects::GitOid::from_hex(head).unwrap()).is_ok(),
                "{pname} head must survive GC"
            );
        }
        // Contract A1: GC & `--attach` protect legacy nested projects on disk, while `Repo::open` and
        // `Repo::list_projects` accept only flat top-level projects `<home>/projects/<name>`.
        assert!(
            org_repo.line_new("landing", None, Some(&leg24_home.join("projects/org/lines/team"))).is_err(),
            "--attach must refuse non-empty directory"
        );
        assert!(Repo::open(&leg24_home, "org/lines/team").is_err(), "nested `/` project names must be refused on open");
        assert_eq!(
            Repo::list_projects(&leg24_home).unwrap(),
            ["org"],
            "nested legacy dir must not be listed as a separate project"
        );
        // Deleting line `app` in `org` must NOT delete a legacy nested project at `org/caches/app`!
        org_repo.line_new("app", None, None).unwrap();
        org_repo.line_delete("app", false).unwrap();
        assert!(
            leg24_home.join("projects/org/caches/app/meta.sqlite").is_file(),
            "line_delete must never delete a nested legacy project under caches/"
        );

        // (2) Ignored gitlink replaced by regular file is detected and committed as `100644`!
        let gl24_l = r18.line_new("r24-gl-ignored-swap", None, None).unwrap();
        let gl24_dir = Path::new(&gl24_l.path);
        fs::write(gl24_dir.join(".gitignore"), "dep_ign\n").unwrap();
        let _ = snap_msg(&r18, "r24-gl-ignored-swap", "gi");
        let gl24_head = r18.get_line("r24-gl-ignored-swap").unwrap().unwrap().layer_heads[MAIN_LAYER].clone();
        fs::write(gl24_dir.join(".gitmodules"), "").unwrap();
        fs::create_dir_all(gl24_dir.join("dep_ign")).unwrap();
        assert!(
            std::process::Command::new("git")
                .arg("-C")
                .arg(gl24_dir)
                .args(["update-index", "--add", "--cacheinfo", &format!("160000,{gl24_head},dep_ign")])
                .status()
                .unwrap()
                .success()
        );
        let _ = snap_msg(&r18, "r24-gl-ignored-swap", "add ign gl");
        fs::remove_dir(gl24_dir.join("dep_ign")).unwrap();
        fs::write(gl24_dir.join("dep_ign"), "unique-content\n").unwrap();
        assert!(std::process::Command::new("git").arg("-C").arg(gl24_dir).args(["add", "dep_ign"]).status().unwrap().success());
        let c_ig = snap_msg(&r18, "r24-gl-ignored-swap", "replace ign gl");
        let e_ig = r18.read_git_tree_entries(&layr_objects::GitOid::from_hex(&c_ig[0].tree_id).unwrap()).unwrap();
        assert_eq!(
            e_ig.get("dep_ign").map(|e| e.mode),
            Some(0o100644),
            "ignored gitlink replaced by file must be committed as 100644"
        );

        // Round 25 regressions:
        // (1) Probing an unrelated app `meta.sqlite` in a workspace subdir (as project discovery
        //     does) NEVER mutates it.
        let app_db_dir = r18.project_dir.join("lines/main/app_data");
        fs::create_dir_all(&app_db_dir).unwrap();
        let app_db = app_db_dir.join("meta.sqlite");
        {
            let conn = rusqlite::Connection::open(&app_db).unwrap();
            conn.execute("CREATE TABLE items (id INTEGER PRIMARY KEY)", []).unwrap();
        }
        assert!(!ProjectDb::is_layr_project_db(&app_db));
        {
            let conn = rusqlite::Connection::open(&app_db).unwrap();
            let uv: i32 = conn.pragma_query_value(None, "user_version", |r| r.get(0)).unwrap();
            let layr_tbls: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name IN ('layers','lines','commits')",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(uv, 0, "unrelated app meta.sqlite user_version must not be modified");
            assert_eq!(layr_tbls, 0, "unrelated app meta.sqlite must not receive Layr tables");
        }

        // (2) Deeply nested (34 levels) and edge-named legacy projects (`org/caches/main/team`,
        //     `org/lines/main/team`, `org/caches/_unpacked/team`, `.layr-clone-abort-archive`) survive GC!
        let leg25_home = tmp_home("r25-gc-deep");
        let deep_rel = format!("org/runs/run-team/{}app", "a/".repeat(34));
        let deep_names = vec![
            "org".to_string(),
            "org/caches/main/team".to_string(),
            "org/lines/main/team".to_string(),
            "org/caches/_unpacked/team".to_string(),
            ".layr-clone-abort-archive".to_string(),
            deep_rel.clone(),
        ];
        let mut deep_heads = Vec::new();
        for pname in &deep_names {
            let pdir = leg25_home.join("projects").join(pname);
            deep_heads
                .push((pname.clone(), seed_legacy_project(&leg25_home, &pdir, "seed25", pname, &format!("unique25-{pname}\n"))));
        }
        assert!(dir_contains_project_db(&leg25_home.join("projects/org/runs/run-team")));
        Repo::gc_all_projects(&leg25_home, std::time::Duration::ZERO).unwrap();
        let org25 = Repo::open(&leg25_home, "org").unwrap();
        for (pname, head) in &deep_heads {
            assert!(leg25_home.join("projects").join(pname).join("meta.sqlite").is_file(), "{pname} must survive GC");
            assert!(
                org25.pool.get_git_object(&layr_objects::GitOid::from_hex(head).unwrap()).is_ok(),
                "{pname} head must survive GC"
            );
        }

        // (3) Deterministic v2.6.4-compatible alphabetical layer routing (`zteam` + `apersonal` upgraded from v2.6.4):
        let upgraded_layers = vec![
            LayerRecord {
                name: "zteam".into(),
                visibility: LayerVisibility::Private,
                key_id: None,
                wrapped_keys: vec![],
                paths: vec!["docs/**".into()],
                remote_url: None,
                created_at: 100,
            },
            LayerRecord {
                name: "apersonal".into(),
                visibility: LayerVisibility::Private,
                key_id: None,
                wrapped_keys: vec![],
                paths: vec!["docs/personal/**".into()],
                remote_url: None,
                created_at: 200,
            },
        ];
        let router25 = LayerRouter::from_layers(&upgraded_layers).unwrap();
        assert_eq!(router25.layer_for_path("docs/personal/note"), "apersonal");

        // Round 26 regressions:
        // (1) Colliding table-name app `meta.sqlite` is NOT mistaken for Layr DB and acquires no `-wal`/`-shm`!
        let col_dir = r18.project_dir.join("lines/main/col_app");
        fs::create_dir_all(&col_dir).unwrap();
        let col_db = col_dir.join("meta.sqlite");
        {
            let conn = rusqlite::Connection::open(&col_db).unwrap();
            conn.execute_batch("PRAGMA user_version=1; CREATE TABLE layers(id INT); CREATE TABLE lines(id INT); CREATE TABLE commits(id INT, layer TEXT, change_id INT);").unwrap();
        }
        assert_eq!(ProjectDb::probe_layr_project_db(&col_db), Some(false));
        assert!(!col_dir.join("meta.sqlite-wal").exists(), "discovery must not spawn -wal on unrelated app DB");
        {
            let conn = rusqlite::Connection::open(&col_db).unwrap();
            let uv: i32 = conn.pragma_query_value(None, "user_version", |r| r.get(0)).unwrap();
            assert_eq!(uv, 1, "colliding-table app DB must not be migrated");
        }

        // (2) Exclusively locked Layr DB causes `probe_layr_project_db` -> `None`, `dir_contains_project_db` -> `true`,
        //     and `gc_all_projects` to delete 0 live objects!
        let lock_home = tmp_home("r26-gc-lock");
        let lock_repo = Repo::init(&lock_home, "org").unwrap();
        fs::write(lock_repo.project_dir.join("lines/main/live.txt"), "keep-me\n").unwrap();
        let _ = lock_repo.commit(MAIN_LAYER, CommitOptions { message: "live".into(), ..Default::default() }).unwrap();
        let live_head = lock_repo.get_line(MAIN_LAYER).unwrap().unwrap().layer_heads[MAIN_LAYER].clone();
        // Another process holds the lock while this one has no open connection, as after a
        // finished command: drop the handle (and its shared connection) first.
        let (lock_dir, lock_pool) = (lock_repo.project_dir.clone(), lock_repo.pool.clone());
        drop(lock_repo);
        {
            let locker = rusqlite::Connection::open(lock_dir.join("meta.sqlite")).unwrap();
            locker.execute_batch("PRAGMA locking_mode=EXCLUSIVE; BEGIN EXCLUSIVE;").unwrap();
            let _: i64 = locker.query_row("SELECT COUNT(*) FROM commits", [], |r| r.get(0)).unwrap();
            assert_eq!(ProjectDb::probe_layr_project_db(&lock_dir.join("meta.sqlite")), None, "locked Layr DB must return None");
            assert!(dir_contains_project_db(&lock_dir), "locked Layr DB must still protect directory");
            let gc_locked = Repo::gc_all_projects(&lock_home, std::time::Duration::ZERO).unwrap();
            assert_eq!(gc_locked.deleted_objects, 0, "GC must fail-closed when any Layr DB is locked");
            let _ = locker.execute_batch("ROLLBACK;");
        }
        // (2b) Nonempty WAL + missing SHM, and truncated 0-byte WAL + missing SHM under
        // `locking_mode=EXCLUSIVE; BEGIN EXCLUSIVE;`, must both stay fail-closed (`None`),
        // while an unlocked 0-byte WAL + missing SHM probes as `Some(true)`.
        {
            let db_p = lock_dir.join("meta.sqlite");
            let wal_p = lock_dir.join("meta.sqlite-wal");
            let shm_p = lock_dir.join("meta.sqlite-shm");
            let reader = rusqlite::Connection::open(&db_p).unwrap();
            reader.execute_batch("BEGIN DEFERRED; SELECT COUNT(*) FROM refs;").unwrap();
            let w = rusqlite::Connection::open(&db_p).unwrap();
            w.execute_batch("PRAGMA wal_autocheckpoint = 0; UPDATE refs SET updated_at = updated_at + 1;").unwrap();
            let saved_wal = fs::read(&wal_p).unwrap();
            assert!(!saved_wal.is_empty(), "WAL must be nonempty before removing SHM");
            drop(w);
            drop(reader);
            fs::write(&wal_p, &saved_wal).unwrap();
            let _ = fs::remove_file(&shm_p);
            assert!(wal_p.metadata().unwrap().len() > 0 && !shm_p.exists());
            assert_eq!(ProjectDb::probe_layr_project_db(&db_p), None, "nonempty WAL + missing SHM must fail closed");
            // Exclusive writer truncates WAL to 0 bytes and holds EXCLUSIVE lock with no -shm:
            let locker = rusqlite::Connection::open(&db_p).unwrap();
            locker.execute_batch("PRAGMA locking_mode=EXCLUSIVE; PRAGMA wal_checkpoint(TRUNCATE); BEGIN EXCLUSIVE;").unwrap();
            let _: i64 = locker.query_row("SELECT COUNT(*) FROM commits", [], |r| r.get(0)).unwrap();
            let _ = fs::remove_file(&shm_p);
            assert_eq!(wal_p.metadata().unwrap().len(), 0);
            assert_eq!(
                ProjectDb::probe_layr_project_db(&db_p),
                None,
                "0-byte WAL + missing SHM under exclusive lock must stay fail-closed"
            );
            let _ = locker.execute_batch("ROLLBACK;");
            drop(locker);
            // Unlocked 0-byte WAL + missing SHM must still succeed read-only without creating -shm:
            fs::write(&wal_p, b"").unwrap();
            let _ = fs::remove_file(&shm_p);
            assert_eq!(ProjectDb::probe_layr_project_db(&db_p), Some(true));
            assert!(!shm_p.exists(), "read-only probe must not create -shm");
        }
        assert!(lock_pool.get_git_object(&layr_objects::GitOid::from_hex(&live_head).unwrap()).is_ok());

        // (3) Legacy nested projects under `.git/team` and `sub/git/app` (with bare git dir) survive GC!
        let bare_sub = lock_home.join("projects/org/sub/git");
        fs::create_dir_all(bare_sub.join("objects")).unwrap();
        fs::create_dir_all(bare_sub.join("refs")).unwrap();
        fs::write(bare_sub.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        let mut git_nested_heads = Vec::new();
        for pname in ["org/.git/team", "org/sub/git/app", "org/sub/git/objects/nested"] {
            let pdir = lock_home.join("projects").join(pname);
            git_nested_heads.push((pname, seed_legacy_project(&lock_home, &pdir, "seed26", pname, &format!("u26-{pname}\n"))));
        }
        Repo::gc_all_projects(&lock_home, std::time::Duration::ZERO).unwrap();
        for (pname, head) in &git_nested_heads {
            assert!(lock_pool.get_git_object(&layr_objects::GitOid::from_hex(head).unwrap()).is_ok(), "{pname} must survive GC");
        }
        // Round 27 & 28: corrupt Layr meta.sqlite (byte 100 AND byte 21 NotADatabase) causes GC to fail-closed!
        {
            let db_p = lock_dir.join("meta.sqlite");
            let orig = fs::read(&db_p).unwrap();
            for off in [100usize, 21usize] {
                let mut bad = orig.clone();
                if bad.len() > off + 1 {
                    bad[off] ^= 0x01;
                }
                fs::write(&db_p, &bad).unwrap();
                assert_eq!(ProjectDb::probe_layr_project_db(&db_p), None, "corrupt byte {off} must fail-closed as None");
                let gc_c = Repo::gc_all_projects(&lock_home, std::time::Duration::ZERO).unwrap();
                assert_eq!(gc_c.deleted_objects, 0, "GC must delete 0 objects when byte {off} is corrupt");
            }
            fs::write(&db_p, &orig).unwrap();
        }

        // Round 27 & 28: 17-option brace, escaped brace/comma, char-class comma inside braces, git-under-encrypted, symmetric check!
        let r27_g = Repo::init(&r18_home, "r27-globs").unwrap();
        r27_g.create_private_layer("aaa", vec!["**/*.pem".into()]).unwrap();
        assert!(
            r27_g.create_git_layer("team", vec!["certs/**".into()], None).is_err(),
            "git layer under higher encrypted layer must be refused"
        );
        assert!(
            r27_g.create_private_layer("private", vec![".env*".into()]).is_err(),
            "overlapping .env* under **/*.pem must be refused symmetrically"
        );
        let r27_b = Repo::init(&r18_home, "r27-braces").unwrap();
        r27_b.create_asset_layer("assets", vec![r"docs/\{name\}/**".into()], None).unwrap();
        assert!(
            r27_b.create_private_layer("private", vec![r"docs/\{*/**".into()]).is_err(),
            "escaped brace overlap must be caught"
        );
        let r27_17 = Repo::init(&r18_home, "r27-17").unwrap();
        r27_17.create_private_layer("reports", vec!["records/**".into()]).unwrap();
        assert!(
            r27_17.create_private_layer("archive", vec!["{a,b,c,d,e,f,g,h,i,j,k,l,m,n,o,p,records}/2026/*.csv".into()]).is_err(),
            "17-option brace glob must not truncate"
        );
        let r28_c = Repo::init(&r18_home, "r28-brace-cls").unwrap();
        r28_c.create_private_layer("secrets", vec!["secrets/*.pem".into()]).unwrap();
        assert!(
            r28_c.create_private_layer("aaa", vec!["{[!,]ecrets/[!x]*.pem,zz}".into()]).is_err(),
            "comma inside char class in braces must not bypass overlap check"
        );
        assert!(
            r28_c.create_private_layer("aab", vec![r"{secrets/a\,b.pem,zz}".into()]).is_err(),
            "escaped comma inside braces must not bypass overlap check"
        );

        // Round 28: widening layr.toml immediately routes new files on status+commit, and undeclared private layer never leaks to main!
        let r28_w = Repo::init(&r18_home, "r28-widen").unwrap();
        r28_w.create_private_layer("private", vec![".env*".into()]).unwrap();
        let w_main = std::path::PathBuf::from(r28_w.get_line(MAIN_LAYER).unwrap().unwrap().path);
        r28_w.commit(MAIN_LAYER, CommitOptions { message: "init config".into(), ..Default::default() }).unwrap();
        fs::write(
            w_main.join("layr.toml"),
            "[layers.private]\nvisibility = \"private\"\npaths = [\".env*\", \"certs/*.pem\"]\n\
            [layers.reports]\nvisibility = \"private\"\npaths = [\"reports/**\"]\n",
        )
        .unwrap();
        fs::create_dir_all(w_main.join("certs")).unwrap();
        fs::write(w_main.join("certs/sample.pem"), "SECRET-PEM\n").unwrap();
        fs::create_dir_all(w_main.join("reports")).unwrap();
        fs::write(w_main.join("reports/next"), "SECRET-REPORT\n").unwrap();
        let st28 = r28_w.status(MAIN_LAYER).unwrap();
        assert!(
            !st28
                .changes_by_layer
                .get(MAIN_LAYER)
                .is_some_and(|v| v.iter().any(|c| c.path == "certs/sample.pem" || c.path == "reports/next")),
            "widened private & undeclared private files must never show in public main: {:?}",
            st28.changes_by_layer
        );
        assert!(st28.changes_by_layer.get("private").is_some_and(|v| v.iter().any(|c| c.path == "certs/sample.pem")));
        assert!(st28.changes_by_layer.get("reports").is_some_and(|v| v.iter().any(|c| c.path == "reports/next")));
        // Committing main + private with --layer must never leak certs/sample.pem or reports/next into main!
        let c_main = r28_w
            .commit(MAIN_LAYER, CommitOptions { message: "cfg".into(), layer: Some(MAIN_LAYER.into()), ..Default::default() })
            .unwrap();
        let main_files = r28_w.read_commit_files(&c_main[0]).unwrap();
        assert!(
            !main_files.contains_key("certs/sample.pem") && !main_files.contains_key("reports/next"),
            "private paths must never enter public main commit"
        );
        let c_priv = r28_w
            .commit(MAIN_LAYER, CommitOptions { message: "pem".into(), layer: Some("private".into()), ..Default::default() })
            .unwrap();
        assert!(
            r28_w.read_commit_files(&c_priv[0]).unwrap().contains_key("certs/sample.pem"),
            "certs/sample.pem must commit into private layer"
        );
        assert!(
            r28_w
                .commit(MAIN_LAYER, CommitOptions { message: "rep".into(), layer: Some("reports".into()), ..Default::default() })
                .is_err(),
            "undeclared reports must refuse commit without key"
        );
        // Round 29: (a) `layer create reports` succeeds after `layr.toml` declaration (no keyless stub in SQLite!)
        assert!(r28_w.get_layer("reports").unwrap().is_none(), "undeclared private layer must not persist keyless stub");
        r28_w.create_private_layer("reports", vec!["reports/**".into()]).unwrap();
        // (b) Forked line with older narrower layr.toml still commits cleanly, and rejected mixed snap leaves SQLite untouched!
        let r29_f = Repo::init(&r18_home, "r29-fork").unwrap();
        r29_f.create_private_layer("private", vec![".env*".into()]).unwrap();
        let f_main = std::path::PathBuf::from(r29_f.get_line(MAIN_LAYER).unwrap().unwrap().path);
        r29_f.commit(MAIN_LAYER, CommitOptions { message: "init".into(), ..Default::default() }).unwrap();
        let f_side = r29_f.line_new("feat", None, None).unwrap();
        // Rejected mixed snap must NOT persist widened paths to SQLite:
        fs::write(f_main.join("layr.toml"), "[layers.private]\nvisibility = \"private\"\npaths = [\".env*\", \"*.pem\"]\n")
            .unwrap();
        fs::write(f_main.join("s.pem"), "S\n").unwrap();
        assert!(r29_f.commit(MAIN_LAYER, CommitOptions { message: "rej".into(), ..Default::default() }).is_err());
        assert_eq!(
            r29_f.get_layer("private").unwrap().unwrap().paths,
            vec![".env*".to_string()],
            "rejected snap must not mutate DB paths"
        );
        // Commit widening on main, then commit on older forked line feat (old layr.toml):
        r29_f.commit(MAIN_LAYER, CommitOptions { message: "widen".into(), allow_mixed: true, ..Default::default() }).unwrap();
        fs::write(std::path::Path::new(&f_side.path).join("work.txt"), "ok\n").unwrap();
        snap_msg(&r29_f, "feat", "side work");
        // (c) Project-local layr.toml protects private paths even when working line lacks layr.toml!
        let r29_pl = Repo::init(&r18_home, "r29-proj-local").unwrap();
        fs::write(r29_pl.project_dir.join("layr.toml"), "[layers.reports]\nvisibility = \"private\"\npaths = [\"reports/**\"]\n")
            .unwrap();
        let pl_main = std::path::PathBuf::from(r29_pl.get_line(MAIN_LAYER).unwrap().unwrap().path);
        fs::create_dir_all(pl_main.join("reports")).unwrap();
        fs::write(pl_main.join("reports/x"), "SECRET\n").unwrap();
        let st_pl = r29_pl.status(MAIN_LAYER).unwrap();
        assert!(
            st_pl.changes_by_layer.get(MAIN_LAYER).is_none_or(|v| v.is_empty()),
            "project-local private rule must keep reports/x out of main"
        );
        assert!(r29_pl.commit(MAIN_LAYER, CommitOptions { message: "x".into(), ..Default::default() }).is_err());
        // (d) Narrowing a git layer via layr.toml must still be refused when an uncommitted file would move to main!
        let r29_gn = Repo::init(&r18_home, "r29-git-narrow").unwrap();
        r29_gn.create_git_layer("team", vec!["team/**".into()], None).unwrap();
        let gn_main = std::path::PathBuf::from(r29_gn.get_line(MAIN_LAYER).unwrap().unwrap().path);
        r29_gn.commit(MAIN_LAYER, CommitOptions { message: "init".into(), ..Default::default() }).unwrap();
        fs::create_dir_all(gn_main.join("team/x")).unwrap();
        fs::write(gn_main.join("team/x/secret.txt"), "TEAM\n").unwrap();
        fs::write(gn_main.join("layr.toml"), "[layers.team]\nvisibility = \"git\"\npaths = [\"team/a/**\"]\n").unwrap();
        assert!(
            r29_gn
                .commit(
                    MAIN_LAYER,
                    CommitOptions { message: "narrow".into(), layer: Some(MAIN_LAYER.into()), ..Default::default() }
                )
                .is_err(),
            "narrowing git layer with uncommitted file must be refused"
        );
        // (e) Lazy (unmaterialized) line returns clean status and refuses commit (never commits deletions)!
        r29_gn
            .db
            .write(|tx| {
                tx.execute("UPDATE lines SET mount_kind = 'lazy' WHERE name = 'main'", [])?;
                Ok(())
            })
            .unwrap();
        assert!(
            r29_gn.status(MAIN_LAYER).unwrap().changes_by_layer.is_empty(),
            "lazy line must not report unmaterialized files as deleted"
        );
        assert!(
            r29_gn.commit(MAIN_LAYER, CommitOptions { message: "noop".into(), ..Default::default() }).is_err(),
            "lazy line must refuse commit"
        );

        // Round 30 regressions:
        // (1) Pairwise overlapping declarations in layr.toml (new git + new private) never expose private files in main!
        let r30_ov = Repo::init(&r18_home, "r30-pair-overlap").unwrap();
        let ov_main = std::path::PathBuf::from(r30_ov.get_line(MAIN_LAYER).unwrap().unwrap().path);
        fs::create_dir_all(ov_main.join("reports")).unwrap();
        fs::write(ov_main.join("reports/x"), "SECRET-R30\n").unwrap();
        fs::write(ov_main.join("layr.toml"), "[layers.docs]\nvisibility = \"git\"\npaths = [\"reports/public/**\"]\n[layers.reports]\nvisibility = \"private\"\npaths = [\"reports/**\"]\n").unwrap();
        let st30 = r30_ov.status(MAIN_LAYER).unwrap();
        assert!(
            !st30.changes_by_layer.get(MAIN_LAYER).is_some_and(|v| v.iter().any(|c| c.path == "reports/x")),
            "reports/x must never route to main"
        );
        assert!(
            r30_ov
                .commit(
                    MAIN_LAYER,
                    CommitOptions { message: "init".into(), layer: Some(MAIN_LAYER.into()), ..Default::default() }
                )
                .is_err(),
            "pairwise overlap between new git & private declarations must be refused"
        );
        // (2) Re-creating existing git layer with narrowed paths is refused when uncommitted file would move to main!
        let r30_gl = Repo::init(&r18_home, "r30-git-recreate").unwrap();
        r30_gl.create_git_layer("team", vec!["team/**".into()], None).unwrap();
        let gl_main = std::path::PathBuf::from(r30_gl.get_line(MAIN_LAYER).unwrap().unwrap().path);
        r30_gl.commit(MAIN_LAYER, CommitOptions { message: "init".into(), ..Default::default() }).unwrap();
        fs::create_dir_all(gl_main.join("team/x")).unwrap();
        fs::write(gl_main.join("team/x/work.txt"), "TEAM-R30\n").unwrap();
        assert!(
            r30_gl.create_git_layer("team", vec!["team/a/**".into()], None).is_err(),
            "recreating git layer with narrower paths must check routing preservation"
        );
        // (3) Rejected protected-ref commit does NOT persist widened routing to SQLite!
        let r30_pr = Repo::init(&r18_home, "r30-prot").unwrap();
        r30_pr.create_private_layer("reports", vec!["reports/**".into()]).unwrap();
        let pr_main = std::path::PathBuf::from(r30_pr.get_line(MAIN_LAYER).unwrap().unwrap().path);
        r30_pr.commit(MAIN_LAYER, CommitOptions { message: "init".into(), ..Default::default() }).unwrap();
        r30_pr.protect_ref("refs/heads/main", vec![], true).unwrap();
        fs::write(
            pr_main.join("layr.toml"),
            "[layers.reports]\nvisibility = \"private\"\npaths = [\"reports/**\", \"more/**\"]\n",
        )
        .unwrap();
        assert!(r30_pr.commit(MAIN_LAYER, CommitOptions { message: "blocked".into(), ..Default::default() }).is_err());
        assert_eq!(
            r30_pr.get_layer("reports").unwrap().unwrap().paths,
            vec!["reports/**".to_string()],
            "rejected protected-ref commit must not persist widened paths"
        );

        // Round 31 regressions:
        // (1) `create_private_layer` over a config-only private declaration preserves paths, refuses narrowing/visibility change!
        let r31 = Repo::init(&r18_home, "r31-cfg-only").unwrap();
        let r31_main = std::path::PathBuf::from(r31.get_line(MAIN_LAYER).unwrap().unwrap().path);
        fs::write(r31_main.join("layr.toml"), "[layers.reports]\nvisibility=\"private\"\npaths=[\"reports/**\"]\n").unwrap();
        r31.commit(MAIN_LAYER, CommitOptions { message: "declare".into(), ..Default::default() }).unwrap();
        fs::create_dir_all(r31_main.join("reports")).unwrap();
        fs::write(r31_main.join("reports/test.txt"), "SYNTH\n").unwrap();
        assert!(
            r31.create_private_layer("reports", vec!["reports/a/**".into()]).is_err(),
            "narrowing config-only private layer must be refused"
        );
        assert!(
            r31.create_git_layer("reports", vec!["reports/**".into()], None).is_err(),
            "downgrading config-only private layer to git must be refused"
        );
        // (2) Narrowing a config-only encrypted declaration is refused at commit AND on merge/land!
        let r31_n = r31.line_new("narrow", None, None).unwrap();
        fs::write(
            std::path::Path::new(&r31_n.path).join("layr.toml"),
            "[layers.reports]\nvisibility=\"private\"\npaths=[\"reports/a/**\"]\n",
        )
        .unwrap();
        assert!(
            r31.commit("narrow", CommitOptions { message: "narrow".into(), ..Default::default() }).is_err(),
            "committing narrowed config-only private declaration must be refused"
        );
        // Creating with empty paths inherits declared paths (`reports/**`) instead of publishing `reports/test.txt`!
        let created_r31 = r31.create_private_layer("reports", vec![]).unwrap();
        assert_eq!(created_r31.paths, vec!["reports/**".to_string()]);
        // (3) Immutable refs cannot be advanced by `commit`, `merge`, or `set_ref`, and `set_ref(..., true)` marks existing ref immutable!
        let r31_imm = Repo::init(&r18_home, "r31-imm").unwrap();
        let imm_main = std::path::PathBuf::from(r31_imm.get_line(MAIN_LAYER).unwrap().unwrap().path);
        fs::write(imm_main.join("a"), "1\n").unwrap();
        let c_imm = r31_imm.commit(MAIN_LAYER, CommitOptions { message: "init".into(), ..Default::default() }).unwrap();
        r31_imm.set_ref(MAIN_LAYER, "refs/heads/main", &c_imm[0].oid, true).unwrap();
        assert!(
            r31_imm.get_ref(MAIN_LAYER, "refs/heads/main").unwrap().unwrap().immutable,
            "set_ref --immutable must mark existing mutable ref immutable"
        );
        fs::write(imm_main.join("a"), "2\n").unwrap();
        assert!(
            r31_imm.commit(MAIN_LAYER, CommitOptions { message: "blocked".into(), ..Default::default() }).is_err(),
            "commit must not advance immutable ref"
        );
        // (4) `line_new` refuses lazy base cleanly without leaving behind a registered line!
        r31_imm
            .db
            .write(|tx| {
                tx.execute("UPDATE lines SET mount_kind = 'lazy' WHERE name = 'main'", [])?;
                Ok(())
            })
            .unwrap();
        assert!(r31_imm.line_new("early", None, None).is_err());
        assert!(r31_imm.get_line("early").unwrap().is_none(), "failed line_new must not leave registered line");
        assert!(r31_imm.delete_ref(MAIN_LAYER, "refs/heads/main").is_err(), "delete_ref must refuse immutable ref");

        // Round 32 regressions:
        // (1) Config-only `reports/**` cannot be narrowed to `reports/a/**` even with 0 files on disk (create, commit, OR merge),
        //     sibling line cannot downgrade it to `git`, and intermediate branch history with `reports/x` cannot merge!
        let r32 = Repo::init(&r18_home, "r32-cfg-strict").unwrap();
        let r32_main = std::path::PathBuf::from(r32.get_line(MAIN_LAYER).unwrap().unwrap().path);
        fs::write(r32_main.join("base.txt"), "base\n").unwrap();
        let c_base32 = r32.commit(MAIN_LAYER, CommitOptions { message: "base".into(), ..Default::default() }).unwrap();
        let r32_hist = r32.line_new("hist", None, None).unwrap();
        let r32_pre = r32.line_new("pre-narrow", None, None).unwrap();
        // Intermediate commit on `hist` adds then deletes `reports/secret.txt` BEFORE `main` declares `reports/**`!
        let hist_p = std::path::Path::new(&r32_hist.path);
        fs::create_dir_all(hist_p.join("reports")).unwrap();
        fs::write(hist_p.join("reports/secret.txt"), "LEAK\n").unwrap();
        snap_msg(&r32, "hist", "add secret");
        fs::remove_file(hist_p.join("reports/secret.txt")).unwrap();
        snap_msg(&r32, "hist", "rm secret");
        fs::write(
            std::path::Path::new(&r32_pre.path).join("layr.toml"),
            "[layers.reports]\nvisibility=\"private\"\npaths=[\"reports/a/**\"]\n",
        )
        .unwrap();
        snap_msg(&r32, "pre-narrow", "pre-narrow");
        fs::write(r32_main.join("layr.toml"), "[layers.reports]\nvisibility=\"private\"\npaths=[\"reports/**\"]\n").unwrap();
        r32.commit(MAIN_LAYER, CommitOptions { message: "declare".into(), ..Default::default() }).unwrap();
        assert!(
            r32.create_private_layer("reports", vec!["reports/a/**".into()]).is_err(),
            "narrowing config-only private layer without files must be refused"
        );
        assert!(
            r32.merge(MAIN_LAYER, "pre-narrow").is_err(),
            "merging pre-existing narrowed config-only private layer without files must be refused"
        );
        let r32_dg = r32.line_new("downgrade", None, None).unwrap();
        fs::write(
            std::path::Path::new(&r32_dg.path).join("layr.toml"),
            "[layers.reports]\nvisibility=\"git\"\npaths=[\"reports/**\"]\n",
        )
        .unwrap();
        assert!(
            r32.commit("downgrade", CommitOptions { message: "to git".into(), ..Default::default() }).is_err(),
            "sibling line must not downgrade main's config-only private layer to git"
        );
        let hist_merge_err = r32.merge(MAIN_LAYER, "hist").unwrap_err().to_string();
        assert!(hist_merge_err.contains("owned by encrypted layer 'reports'"), "expected routing refusal, got: {hist_merge_err}");
        // (2) `line_new` refuses occupied destination without deleting pre-existing files OR modifying pre-existing ref!
        r32.set_ref(MAIN_LAYER, "refs/heads/occ", &c_base32[0].oid, false).unwrap();
        let occ_dir = r32.project_dir.join("lines/occ");
        fs::create_dir_all(&occ_dir).unwrap();
        fs::write(occ_dir.join("precious"), "KEEP\n").unwrap();
        assert!(r32.line_new("occ", None, None).is_err());
        assert_eq!(
            fs::read_to_string(occ_dir.join("precious")).unwrap(),
            "KEEP\n",
            "failed line_new must preserve pre-existing files"
        );
        assert_eq!(
            r32.get_ref(MAIN_LAYER, "refs/heads/occ").unwrap().unwrap().target_oid,
            c_base32[0].oid,
            "failed line_new must not advance pre-existing ref"
        );

        // Round 33 regressions:
        // (1) Config-only subset, empty paths, removed section, and deleted `layr.toml` are all refused;
        //     unsaved `layr.toml` edits/deletion cannot bypass `create_layer_inner` or `verify_main_commit_routing_safe`!
        let r33 = Repo::init(&r18_home, "r33-strict").unwrap();
        let r33_main = std::path::PathBuf::from(r33.get_line(MAIN_LAYER).unwrap().unwrap().path);
        fs::write(r33_main.join("layr.toml"), "[layers.reports]\nvisibility=\"private\"\npaths=[\"reports/**\",\"drafts/**\"]\n")
            .unwrap();
        r33.commit(MAIN_LAYER, CommitOptions { message: "decl2".into(), ..Default::default() }).unwrap();
        fs::write(r33_main.join("layr.toml"), "[layers.reports]\nvisibility=\"private\"\npaths=[\"reports/**\"]\n").unwrap();
        assert!(
            r33.commit(MAIN_LAYER, CommitOptions { message: "subset".into(), ..Default::default() }).is_err(),
            "subset narrowing of config-only encrypted layer must be refused"
        );
        assert!(
            r33.create_private_layer("reports", vec!["reports/**".into()]).is_err(),
            "unsaved layr.toml edit must not bypass create_private_layer protection"
        );
        fs::write(r33_main.join("layr.toml"), "[layers.reports]\nvisibility=\"private\"\npaths=[]\n").unwrap();
        assert!(
            r33.commit(MAIN_LAYER, CommitOptions { message: "empty".into(), ..Default::default() }).is_err(),
            "emptying config-only encrypted layer paths must be refused"
        );
        fs::remove_file(r33_main.join("layr.toml")).unwrap();
        assert!(
            r33.commit(MAIN_LAYER, CommitOptions { message: "rm cfg".into(), ..Default::default() }).is_err(),
            "deleting layr.toml with committed encrypted layer must be refused"
        );
        assert!(
            r33.create_git_layer("reports", vec!["reports/**".into()], None).is_err(),
            "deleting working layr.toml must not allow visibility downgrade"
        );
        // Deleted working `main/layr.toml` must NOT bypass `verify_main_commit_routing_safe` (e.g. merge queue drain)!
        fs::remove_file(r32_main.join("layr.toml")).unwrap();
        let r32_mrec = r32.get_line(MAIN_LAYER).unwrap().unwrap();
        let r32_hist_head = r32.get_line("hist").unwrap().unwrap().layer_heads[MAIN_LAYER].clone();
        let rm_cfg_merge_err = r32
            .verify_main_commit_routing_safe(r32_mrec.layer_heads.get(MAIN_LAYER).map(String::as_str), &r32_hist_head)
            .unwrap_err()
            .to_string();
        assert!(
            rm_cfg_merge_err.contains("owned by encrypted layer 'reports'"),
            "expected routing refusal with deleted working layr.toml, got: {rm_cfg_merge_err}"
        );
        // Deleting `layr.toml` locally on `r33` keeps `reports/x` out of `main` AND refuses committing `main`!
        fs::create_dir_all(r33_main.join("reports")).unwrap();
        fs::write(r33_main.join("reports/x"), "SECRET\n").unwrap();
        let st33 = r33.status(MAIN_LAYER).unwrap();
        assert!(
            !st33.changes_by_layer.get(MAIN_LAYER).is_some_and(|v| v.iter().any(|c| c.path == "reports/x")),
            "deleted working layr.toml must never route reports/x to main"
        );
        let rm_cfg_snap_err = r33
            .commit(MAIN_LAYER, CommitOptions { message: "rm cfg".into(), layer: Some(MAIN_LAYER.into()), ..Default::default() })
            .unwrap_err()
            .to_string();
        assert!(
            rm_cfg_snap_err.contains("removes encrypted layer 'reports'"),
            "expected encrypted layer removal refusal, got: {rm_cfg_snap_err}"
        );
        // (2) Older line CAN merge/rebase `main` after `main` commits+removes a path then moves it to private!
        let r33_old = Repo::init(&r18_home, "r33-old-sync").unwrap();
        let r33_om = std::path::PathBuf::from(r33_old.get_line(MAIN_LAYER).unwrap().unwrap().path);
        fs::write(r33_om.join("base.txt"), "v1\n").unwrap();
        r33_old.commit(MAIN_LAYER, CommitOptions { message: "base".into(), ..Default::default() }).unwrap();
        let _f_old = r33_old.line_new("feat-old", None, None).unwrap();
        fs::create_dir_all(r33_om.join("reports")).unwrap();
        fs::write(r33_om.join("reports/x.txt"), "oops\n").unwrap();
        r33_old.commit(MAIN_LAYER, CommitOptions { message: "oops".into(), ..Default::default() }).unwrap();
        fs::remove_file(r33_om.join("reports/x.txt")).unwrap();
        r33_old.commit(MAIN_LAYER, CommitOptions { message: "clean".into(), ..Default::default() }).unwrap();
        r33_old.create_private_layer("reports", vec!["reports/**".into()]).unwrap();
        r33_old.commit(MAIN_LAYER, CommitOptions { message: "add priv".into(), ..Default::default() }).unwrap();
        r33_old.merge("feat-old", MAIN_LAYER).expect("older feature line must still be able to merge main");
        // (3) `--attach` refuses existing line path, colliding files, and immutable ref BEFORE writing anything!
        assert!(r33_old.line_new("alias-main", None, Some(&r33_om)).is_err(), "attach onto existing line must be refused");
        let ext_dir = r18_home.join("ext-r33");
        fs::create_dir_all(&ext_dir).unwrap();
        fs::write(ext_dir.join("base.txt"), "PRECIOUS\n").unwrap();
        assert!(r33_old.line_new("ext-collide", None, Some(&ext_dir)).is_err(), "attach must refuse overwriting existing file");
        assert_eq!(fs::read_to_string(ext_dir.join("base.txt")).unwrap(), "PRECIOUS\n");
        assert!(!ext_dir.join(".git").exists(), "failed attach must not create .git");

        // Round 34 regressions:
        // (1) Omitting `paths` from tracked `[layers.reports]` AND deleting tracked `layr.toml` while
        //     project-local has `auto_snap = true` are BOTH refused!
        let r34 = Repo::init(&r18_home, "r34-strict").unwrap();
        let r34_m = std::path::PathBuf::from(r34.get_line(MAIN_LAYER).unwrap().unwrap().path);
        fs::write(r34_m.join("layr.toml"), "[layers.reports]\nvisibility=\"private\"\npaths=[\"reports/**\"]\n").unwrap();
        r34.commit(MAIN_LAYER, CommitOptions { message: "decl".into(), ..Default::default() }).unwrap();
        fs::write(r34_m.join("layr.toml"), "[layers.reports]\nvisibility=\"private\"\n").unwrap();
        assert!(
            r34.commit(MAIN_LAYER, CommitOptions { message: "omit paths".into(), ..Default::default() }).is_err(),
            "omitting paths in tracked layr.toml must be refused"
        );
        fs::write(r34.project_dir.join("layr.toml"), "[layers.reports]\nauto_snap = true\n").unwrap();
        fs::remove_file(r34_m.join("layr.toml")).unwrap();
        assert!(
            r34.commit(MAIN_LAYER, CommitOptions { message: "rm tracked".into(), ..Default::default() }).is_err(),
            "deleting tracked layr.toml must be refused even when local layr.toml has auto_snap"
        );
        // Restore main `layr.toml`, verify sibling line narrowing its own committed expansion is refused!
        fs::write(r34_m.join("layr.toml"), "[layers.reports]\nvisibility=\"private\"\npaths=[\"reports/**\"]\n").unwrap();
        let _ = fs::remove_file(r34.project_dir.join("layr.toml"));
        let r34_f = r34.line_new("feat", None, None).unwrap();
        let r34_fp = std::path::Path::new(&r34_f.path);
        fs::write(r34_fp.join("layr.toml"), "[layers.reports]\nvisibility=\"private\"\npaths=[\"reports/**\",\"drafts/**\"]\n")
            .unwrap();
        snap_msg(&r34, "feat", "widen");
        fs::write(r34_fp.join("layr.toml"), "[layers.reports]\nvisibility=\"private\"\npaths=[\"reports/**\"]\n").unwrap();
        fs::create_dir_all(r34_fp.join("drafts")).unwrap();
        fs::write(r34_fp.join("drafts/s.txt"), "LEAK\n").unwrap();
        let st34 = r34.status("feat").unwrap();
        assert!(
            !st34.changes_by_layer.get(MAIN_LAYER).is_some_and(|v| v.iter().any(|c| c.path == "drafts/s.txt")),
            "narrowed working layr.toml on sibling must keep drafts/s.txt out of main"
        );
        assert!(
            r34.commit(
                "feat",
                CommitOptions { message: "narrow back".into(), layer: Some(MAIN_LAYER.into()), ..Default::default() }
            )
            .is_err(),
            "sibling line narrowing its own committed encrypted patterns must be refused"
        );
        // (2) `--attach` forbids `<project_dir>` subpaths (`git/..`, `lines/..`), stores absolute path,
        //     and `line_delete` never follows a symlink at `lines/<name>` to delete an external dir!
        assert!(
            r34.line_new("in-proj", None, Some(&r34.project_dir.join("git/x.git"))).is_err(),
            "attach inside project_dir must be refused"
        );
        let r34_ext_root = tmp_home("r34-ext-root");
        let ext_ok = r34_ext_root.join("ext-r34-ok");
        let att_rec = r34.line_new("ext-ok", None, Some(&ext_ok)).unwrap();
        assert!(Path::new(&att_rec.path).is_absolute(), "attached path must be stored as absolute");
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&ext_ok, r34.project_dir.join("lines/ext-ok")).unwrap();
            fs::write(ext_ok.join("keep-ext"), "SAFE\n").unwrap();
            r34.line_delete("ext-ok", true).unwrap();
            assert_eq!(
                fs::read_to_string(ext_ok.join("keep-ext")).unwrap(),
                "SAFE\n",
                "line_delete must never follow symlink to delete external attached dir"
            );
        }
        // (3) Malformed committed `layr.toml` on `main` does NOT brick `status` or `commit` fixing it!
        let r34_bad = Repo::init(&r18_home, "r34-bad-toml").unwrap();
        let r34_bm = std::path::PathBuf::from(r34_bad.get_line(MAIN_LAYER).unwrap().unwrap().path);
        fs::write(r34_bm.join("layr.toml"), "[checks.unit]\ncommand = [\"true\"]\n").unwrap();
        // Inject a malformed committed `layr.toml` directly as a Git commit (simulating v2.6.4 or `from-git`).
        let bad_blob =
            r34_bad.pool.put_git_object(layr_objects::GitObjKind::Blob, b"[checks.unit]\ncommand = [\"true\"]\n").unwrap();
        let bad_tree = r34_bad
            .pool
            .put_git_object(
                layr_objects::GitObjKind::Tree,
                &layr_objects::encode_git_tree(&[layr_objects::GitTreeEntry {
                    mode: 0o100644,
                    name: "layr.toml".into(),
                    oid: bad_blob,
                }]),
            )
            .unwrap();
        let bad_c = r34_bad
            .pool
            .put_git_object(
                layr_objects::GitObjKind::Commit,
                &layr_objects::encode_git_commit(&layr_objects::GitCommitData {
                    tree: bad_tree,
                    parents: vec![],
                    author_name: "T".into(),
                    author_email: "t@e".into(),
                    timestamp: 1,
                    tz_offset: "+0000".into(),
                    change_id: None,
                    message: "bad".into(),
                }),
            )
            .unwrap();
        let bad_hex = bad_c.to_hex();
        r34_bad.db.write(|tx| {
            tx.execute("INSERT INTO commits(oid, layer, change_id, parents_json, tree_id, author, message_blob, timestamp) VALUES(?1, 'main', 'c-bad', '[]', ?2, 'T', X'626164', 1)", rusqlite::params![&bad_hex, bad_tree.to_hex()])?;
            tx.execute("UPDATE lines SET layer_heads_json = ?1 WHERE name = 'main'", rusqlite::params![format!("{{\"main\":\"{bad_hex}\"}}")])?;
            Ok(())
        }).unwrap();
        r34_bad.set_ref(MAIN_LAYER, "refs/heads/main", &bad_hex, false).unwrap();
        r34_bad.refresh_line_git(MAIN_LAYER).unwrap();
        assert!(r34_bad.status(MAIN_LAYER).is_ok(), "status must work with malformed committed layr.toml");
        fs::write(r34_bm.join("layr.toml"), "[checks.unit]\ncommand = \"true\"\n").unwrap();
        r34_bad
            .commit(MAIN_LAYER, CommitOptions { message: "fix toml".into(), ..Default::default() })
            .expect("commit must be able to repair malformed committed layr.toml");

        // Round 35 regressions:
        // (1) `--attach missing/../existing` normalizes BEFORE checking emptiness (never overwrites existing dir)!
        assert!(
            r34_bad.line_new("dotdot", None, Some(&ext_dir.join("missing/.."))).is_err(),
            "--attach missing/../existing must refuse non-empty dir"
        );
        assert_eq!(fs::read_to_string(ext_dir.join("base.txt")).unwrap(), "PRECIOUS\n");
        // (2) Project-local `paths` cannot mask deleting tracked `layr.toml`!
        fs::write(r34.project_dir.join("layr.toml"), "[layers.reports]\nvisibility=\"private\"\npaths=[\"reports/**\"]\n")
            .unwrap();
        fs::remove_file(r34_m.join("layr.toml")).unwrap();
        assert!(
            r34.commit(MAIN_LAYER, CommitOptions { message: "masked rm".into(), ..Default::default() }).is_err(),
            "project-local paths must not mask deleting tracked encrypted layr.toml"
        );
        // (3) Sibling's encrypted declaration wins over main's same-name `git` layer in read-only routing!
        let r35_col = Repo::init(&r18_home, "r35-vis-col").unwrap();
        let r35_cm = std::path::PathBuf::from(r35_col.get_line(MAIN_LAYER).unwrap().unwrap().path);
        fs::write(r35_cm.join("a.txt"), "1\n").unwrap();
        r35_col.commit(MAIN_LAYER, CommitOptions { message: "init".into(), ..Default::default() }).unwrap();
        let r35_f = r35_col.line_new("feat", None, None).unwrap();
        let r35_fp = std::path::Path::new(&r35_f.path);
        fs::write(r35_fp.join("layr.toml"), "[layers.reports]\nvisibility=\"private\"\npaths=[\"drafts/**\"]\n").unwrap();
        snap_msg(&r35_col, "feat", "feat priv");
        fs::write(r35_cm.join("layr.toml"), "[layers.reports]\nvisibility=\"git\"\npaths=[\"other/**\"]\n").unwrap();
        r35_col.commit(MAIN_LAYER, CommitOptions { message: "main git".into(), ..Default::default() }).unwrap();
        fs::create_dir_all(r35_fp.join("drafts")).unwrap();
        fs::write(r35_fp.join("drafts/a"), "SECRET\n").unwrap();
        let st35 = r35_col.status("feat").unwrap();
        assert!(
            !st35.changes_by_layer.get(MAIN_LAYER).is_some_and(|v| v.iter().any(|c| c.path == "drafts/a")),
            "main git layer must never shadow sibling encrypted declaration"
        );

        // Round 36 regressions:
        // (1) `_attach` line name does NOT deadlock, and cross-project attach to same dir is refused!
        let r36_att = r34_ext_root.join("r36-attach-dir");
        fs::create_dir_all(&r36_att).unwrap();
        r35_col.line_new("_attach", None, Some(&r36_att)).expect("line named `_attach` with --attach must not deadlock");
        assert!(
            r34_bad.line_new("other-att", None, Some(&r36_att)).is_err(),
            "cross-project attach to already-attached dir must fail"
        );
        // (2) Native line delete never deletes pre-existing unrelated `vfs-state/<name>` or `checkpoints/<name>`!
        fs::create_dir_all(r35_col.project_dir.join("vfs-state/nat36")).unwrap();
        fs::write(r35_col.project_dir.join("vfs-state/nat36/keep.txt"), "KEEP").unwrap();
        fs::create_dir_all(r35_col.project_dir.join("checkpoints/nat36")).unwrap();
        fs::write(r35_col.project_dir.join("checkpoints/nat36/keep.txt"), "KEEP").unwrap();
        r35_col.line_new("nat36", None, None).unwrap();
        r35_col.line_delete("nat36", false).unwrap();
        assert_eq!(fs::read_to_string(r35_col.project_dir.join("vfs-state/nat36/keep.txt")).unwrap(), "KEEP");
        assert_eq!(fs::read_to_string(r35_col.project_dir.join("checkpoints/nat36/keep.txt")).unwrap(), "KEEP");
        // (3) Private-vs-asset visibility collision keeps `drafts/a` out of `main` in read-only `status`!
        let r36_pa = Repo::init(&r18_home, "r36-priv-asset").unwrap();
        let r36_pm = std::path::PathBuf::from(r36_pa.get_line(MAIN_LAYER).unwrap().unwrap().path);
        fs::write(r36_pm.join("a.txt"), "1\n").unwrap();
        r36_pa.commit(MAIN_LAYER, CommitOptions { message: "init".into(), ..Default::default() }).unwrap();
        let r36_f = r36_pa.line_new("feat", None, None).unwrap();
        let r36_fp = std::path::Path::new(&r36_f.path);
        fs::write(r36_fp.join("layr.toml"), "[layers.reports]\nvisibility=\"private\"\npaths=[\"drafts/**\"]\n").unwrap();
        snap_msg(&r36_pa, "feat", "feat priv");
        fs::write(r36_pm.join("layr.toml"), "[layers.reports]\nvisibility=\"asset\"\npaths=[\"other/**\"]\n").unwrap();
        r36_pa.commit(MAIN_LAYER, CommitOptions { message: "main asset".into(), ..Default::default() }).unwrap();
        fs::create_dir_all(r36_fp.join("drafts")).unwrap();
        fs::write(r36_fp.join("drafts/a"), "SECRET\n").unwrap();
        let st36 = r36_pa.status("feat").unwrap();
        assert!(
            !st36.changes_by_layer.get(MAIN_LAYER).is_some_and(|v| v.iter().any(|c| c.path == "drafts/a")),
            "main asset layer must not drop sibling private paths into main"
        );
        // (4) Project-local `layr.toml` cannot mask tracked encrypted removal in `verify_main_commit_routing_safe`!
        let r36_rev = Repo::init(&r18_home, "r36-revert-mask").unwrap();
        let r36_rm = std::path::PathBuf::from(r36_rev.get_line(MAIN_LAYER).unwrap().unwrap().path);
        fs::write(r36_rm.join("a.txt"), "1\n").unwrap();
        let c0 = r36_rev.commit(MAIN_LAYER, CommitOptions { message: "base".into(), ..Default::default() }).unwrap().remove(0);
        fs::write(r36_rm.join("layr.toml"), "[layers.reports]\nvisibility=\"private\"\npaths=[\"drafts/**\"]\n").unwrap();
        let c1 =
            r36_rev.commit(MAIN_LAYER, CommitOptions { message: "add reports".into(), ..Default::default() }).unwrap().remove(0);
        fs::write(r36_rev.project_dir.join("layr.toml"), "[layers.reports]\nvisibility=\"private\"\npaths=[\"drafts/**\"]\n")
            .unwrap();
        assert!(
            r36_rev.verify_main_commit_routing_safe(Some(&c1.oid), &c0.oid).is_err(),
            "project-local layr.toml must not mask tracked encrypted removal on revert/land"
        );
        // Round 37 regressions:
        // (1) Forbid `--attach` inside `$LAYR_HOME` (e.g. another project's `caches/` dir)!
        let cross_cache = r35_col.project_dir.join("caches/task");
        fs::create_dir_all(&cross_cache).unwrap();
        assert!(r34_bad.line_new("att-home", None, Some(&cross_cache)).is_err(), "must refuse --attach inside LAYR_HOME");
        // (2) `undo` refuses restoring an external line whose path is now attached by another project!
        let r37_ext = r34_ext_root.join("r37-undo-ext");
        fs::create_dir_all(&r37_ext).unwrap();
        r35_col.line_new("ext37", None, Some(&r37_ext)).unwrap();
        r35_col.line_delete("ext37", false).unwrap();
        fs::remove_dir_all(&r37_ext).unwrap();
        fs::create_dir_all(&r37_ext).unwrap();
        r34_bad.line_new("claim37", None, Some(&r37_ext)).unwrap();
        assert!(r35_col.undo().is_err(), "undo must refuse restoring external line path claimed by another project");
        // Round 38 regressions:
        // (1) `create_private_layer` rejects `/` in layer names!
        assert!(
            r35_col.create_private_layer("p1/sec", vec![".env*".into()]).is_err(),
            "layer names containing `/` must be refused"
        );
        // (2) Native Git notes (`refs/notes/`) are discovered as native-only and survive line delete!
        let r38_nl = r35_col.line_new("notes38", None, None).unwrap();
        let notes_out = Command::new("git")
            .current_dir(&r38_nl.path)
            .args(["-c", "user.name=T", "-c", "user.email=t@e", "notes", "add", "-m", "important", "HEAD"])
            .output()
            .unwrap();
        assert!(notes_out.status.success(), "git notes add failed: {}", String::from_utf8_lossy(&notes_out.stderr));
        assert!(r35_col.list_native_only_refs(None).unwrap().iter().any(|r| r.name == "refs/notes/commits"));
        r35_col.line_delete("notes38", false).unwrap();
        assert!(
            r35_col.list_native_only_refs(None).unwrap().iter().any(|r| r.name == "refs/notes/commits"),
            "shared Git notes must survive line delete"
        );
        // Round 39 regressions:
        // (1) Annotated tag moved outside `refs/tags/` (e.g. `refs/archive/rel39`) is discovered as native-only and survives line delete!
        let r39_ar = r35_col.line_new("arch39", None, None).unwrap();
        let tag_out = Command::new("git")
            .current_dir(&r39_ar.path)
            .args(["-c", "user.name=T", "-c", "user.email=t@e", "tag", "-a", "rel39", "-m", "unique annotation"])
            .output()
            .unwrap();
        assert!(tag_out.status.success());
        let tag_oid = String::from_utf8_lossy(
            &Command::new("git").current_dir(&r39_ar.path).args(["rev-parse", "refs/tags/rel39"]).output().unwrap().stdout,
        )
        .trim()
        .to_string();
        assert!(
            Command::new("git")
                .current_dir(&r39_ar.path)
                .args(["update-ref", "refs/archive/rel39", &tag_oid])
                .status()
                .unwrap()
                .success()
        );
        assert!(Command::new("git").current_dir(&r39_ar.path).args(["tag", "-d", "rel39"]).status().unwrap().success());
        assert!(r35_col.list_native_only_refs(None).unwrap().iter().any(|r| r.name == "refs/archive/rel39"));
        r35_col.line_delete("arch39", false).unwrap();
        assert!(
            r35_col.list_native_only_refs(None).unwrap().iter().any(|r| r.name == "refs/archive/rel39"),
            "shared annotated tag outside refs/tags/ must survive line delete"
        );
        // (2) Top-level symlinked project directory IS discovered by `list_projects` and `discover`,
        //     while a leftover `lines/feat/meta.sqlite` after `undo` is NEVER treated as a project!
        #[cfg(unix)]
        {
            let ext_proj_store = r34_ext_root.join("linked-store");
            let linked_home = tmp_home("r39-linked");
            let linked_repo = Repo::init(&linked_home, "linked").unwrap();
            let linked_orig = linked_repo.project_dir.clone();
            fs::rename(&linked_orig, &ext_proj_store).unwrap();
            std::os::unix::fs::symlink(&ext_proj_store, &linked_orig).unwrap();
            assert_eq!(
                Repo::list_projects(&linked_home).unwrap(),
                vec!["linked".to_string()],
                "symlinked top-level project must be listed"
            );
            // Round 40: symlinked top-level project supports close+refork, GC completeness, and --attach isolation!
            let lr = Repo::open(&linked_home, "linked").unwrap();
            lr.line_new("feat40", None, None).unwrap();
            lr.line_delete("feat40", false).unwrap();
            assert!(
                !ext_proj_store.join("lines/feat40").exists(),
                "closing a line on a symlinked project must remove its workspace"
            );
            // Round 41: undo on a symlinked project restores closed managed line cleanly!
            lr.undo().expect("undo of closed line on symlinked project must succeed");
            assert!(
                ext_proj_store.join("lines/feat40").is_dir(),
                "undo must recreate closed line workspace on symlinked project"
            );
            lr.line_delete("feat40", false).unwrap();
            lr.line_new("feat40", None, None).expect("re-forking closed line on symlinked project must succeed");
            let (gc_dirs, gc_complete) = discover_project_dirs(&linked_home.join("projects"));
            assert!(gc_complete, "top-level symlinked Layr project must keep GC complete");
            assert!(gc_dirs.iter().any(|d| fs::canonicalize(d).ok() == fs::canonicalize(&ext_proj_store).ok()));
            let p2_40 = Repo::init(&linked_home, "p2").unwrap();
            assert!(
                p2_40.line_new("intrude40", None, Some(&ext_proj_store.join("lines/intrude40"))).is_err(),
                "--attach into another symlinked project's store must be refused"
            );
            // Round 40: symlink + `..` follows symlink target for both home and --attach!
            let sym_root = r34_ext_root.join("r40-sym");
            fs::create_dir_all(sym_root.join("target/sub")).unwrap();
            fs::create_dir_all(sym_root.join("wrong")).unwrap();
            std::os::unix::fs::symlink(sym_root.join("target/sub"), sym_root.join("wrong/link")).unwrap();
            let resolved_h = Repo::abs_home_path(&sym_root.join("wrong/link/../store")).unwrap();
            assert_eq!(
                resolved_h,
                fs::canonicalize(sym_root.join("target")).unwrap().join("store"),
                "symlink + .. must resolve via symlink target"
            );
            let att40 = p2_40.line_new("symatt40", None, Some(&sym_root.join("wrong/link/../dest"))).unwrap();
            assert_eq!(std::path::PathBuf::from(&att40.path), fs::canonicalize(sym_root.join("target")).unwrap().join("dest"));
        }
        // (3) `layr.toml` layer names containing `/`, `..`, or `.` are rejected!
        fs::write(r35_cm.join("layr.toml"), "[layers.\"p1/../sec\"]\nvisibility=\"git\"\npaths=[\"x/**\"]\n").unwrap();
        assert!(
            r35_col.sync_declared_layers_with_remote_trust(Some(&r35_cm), false).is_err(),
            "layr.toml layer name with `/` or `..` must be rejected"
        );
        fs::write(r35_cm.join("layr.toml"), "[layers.\".\"]\nvisibility=\"git\"\npaths=[\"x/**\"]\n").unwrap();
        assert!(
            r35_col.sync_declared_layers_with_remote_trust(Some(&r35_cm), false).is_err(),
            "layr.toml layer name `.` must be rejected"
        );
        // Round 40: unforced line_delete refuses deleting a workspace containing a nested legacy project DB,
        // and migrating a nested project to top-level rebinds `lines.path` cleanly without committing an empty tree!
        let r40_home = tmp_home("r40-mig");
        let r40_org = Repo::init(&r40_home, "org").unwrap();
        let r40_ws = r40_org.line_new("workspace", None, None).unwrap();
        let r40_app = Repo::init(&r40_home, "app").unwrap();
        let r40_app_m = std::path::PathBuf::from(r40_app.get_line(MAIN_LAYER).unwrap().unwrap().path);
        fs::write(r40_app_m.join("hello.txt"), "v1\n").unwrap();
        r40_app.commit(MAIN_LAYER, CommitOptions { message: "v1".into(), ..Default::default() }).unwrap();
        let nested_app = std::path::PathBuf::from(&r40_ws.path).join(".layr-cache/app");
        fs::create_dir_all(nested_app.parent().unwrap()).unwrap();
        fs::rename(&r40_app.project_dir, &nested_app).unwrap();
        assert!(
            r40_org.line_delete("workspace", false).is_err(),
            "unforced close must refuse deleting line containing nested project DB"
        );
        let migrated_app = r40_home.join("projects/app_migrated");
        fs::rename(&nested_app, &migrated_app).unwrap();
        let r40_reopened = Repo::open(&r40_home, "app_migrated").unwrap();
        let r40_re_m = std::path::PathBuf::from(r40_reopened.get_line(MAIN_LAYER).unwrap().unwrap().path);
        assert_eq!(r40_re_m, migrated_app.join("lines/main"), "Repo::open must rebind relocated managed line paths");
        fs::write(r40_re_m.join("hello.txt"), "v2\n").unwrap();
        let c40 =
            r40_reopened.commit(MAIN_LAYER, CommitOptions { message: "v2".into(), ..Default::default() }).unwrap().remove(0);
        assert_ne!(
            c40.tree_id, "4b825dc642cb6eb9a060e54bf8d69288fbee4904",
            "migrated project snap must not commit an empty tree"
        );
        // Missing workspace dir must error on status rather than silently deleting tracked files!
        fs::remove_dir_all(&r40_re_m).unwrap();
        assert!(r40_reopened.status(MAIN_LAYER).is_err(), "status on missing workspace dir must fail loudly");
        // Round 41 regressions:
        // (1) Relocating project A -> B, recreating A, and running `B.undo()` never touches A!
        let r41_a = Repo::init(&r40_home, "relA").unwrap();
        let r41_am = std::path::PathBuf::from(r41_a.get_line(MAIN_LAYER).unwrap().unwrap().path);
        fs::write(r41_am.join("f.txt"), "one\n").unwrap();
        r41_a.commit(MAIN_LAYER, CommitOptions { message: "c1".into(), ..Default::default() }).unwrap();
        fs::rename(&r41_a.project_dir, r40_home.join("projects/relB")).unwrap();
        let r41_a2 = Repo::init(&r40_home, "relA").unwrap();
        let r41_a2m = std::path::PathBuf::from(r41_a2.get_line(MAIN_LAYER).unwrap().unwrap().path);
        fs::write(r41_a2m.join("f.txt"), "NEW_A_KEEP\n").unwrap();
        let r41_b = Repo::open(&r40_home, "relB").unwrap();
        r41_b.undo().unwrap();
        assert_eq!(
            fs::read_to_string(r41_a2m.join("f.txt")).unwrap(),
            "NEW_A_KEEP\n",
            "undo on relocated B must never touch recreated A"
        );
        // (2) Unmounted `--attach` line ending in `lines/temp` NEVER rebinds to leftover managed `lines/temp`!
        let ext41 = r34_ext_root.join("r41-ext/lines/temp");
        fs::create_dir_all(&ext41).unwrap();
        let r41_t = r41_b.line_new("temp", None, None).unwrap();
        let leftover_t = std::path::PathBuf::from(&r41_t.path);
        r41_b.undo().unwrap();
        assert!(leftover_t.is_dir());
        r41_b.line_new("temp", None, Some(&ext41)).unwrap();
        fs::rename(r34_ext_root.join("r41-ext"), r34_ext_root.join("r41-ext-off")).unwrap();
        let r41_b2 = Repo::open(&r40_home, "relB").unwrap();
        assert_eq!(
            std::path::PathBuf::from(&r41_b2.get_line("temp").unwrap().unwrap().path),
            fs::canonicalize(r34_ext_root.join("r41-ext-off")).unwrap().parent().unwrap().join("r41-ext/lines/temp"),
            "unmounted --attach line must never rebind to leftover managed dir"
        );
        assert!(r41_b2.status("temp").is_err());
        // (3) Nested legacy project DB under `checkpoints/<sid>/child` survives `line_delete`!
        let r41_ck = r41_b2.line_new("ck41", None, None).unwrap();
        let ck_child = r41_b2.project_dir.join("checkpoints").join(r41_ck.storage_key()).join("child");
        fs::create_dir_all(&ck_child).unwrap();
        fs::copy(r41_b2.project_dir.join("meta.sqlite"), ck_child.join("meta.sqlite")).unwrap();
        r41_b2.line_delete("ck41", false).unwrap();
        assert!(
            ck_child.join("meta.sqlite").is_file(),
            "line_delete must preserve nested legacy project DB inside checkpoints/<sid>"
        );
        // (4) Offline FUSE line (mount_kind='fuse' with same dev as parent) fails closed on `status`!
        let r41_fl = r41_b2.line_new("fuseoff41", None, None).unwrap();
        r41_b2
            .db
            .write(|tx| {
                tx.execute("UPDATE lines SET mount_kind = 'fuse' WHERE name = 'fuseoff41'", [])?;
                Ok(())
            })
            .unwrap();
        assert!(r41_b2.status(&r41_fl.name).is_err(), "offline FUSE line must fail closed on status");
        // Round 42 regressions:
        // (1) Legacy v2.6.4 `--attach <ext>/projects/app/lines/feat` (storage_id=NULL, is_attached=0) stays external!
        let leg_ext = r34_ext_root.join("projects/app/lines/feat42");
        fs::create_dir_all(&leg_ext).unwrap();
        let leg_ext_c = fs::canonicalize(&leg_ext).unwrap();
        r41_b2.line_new("feat42", None, Some(&leg_ext)).unwrap();
        r41_b2
            .db
            .write(|tx| {
                tx.execute("UPDATE lines SET storage_id = NULL, is_attached = 0 WHERE name = 'feat42'", [])?;
                Ok(())
            })
            .unwrap();
        let f42 = r41_b2.get_line("feat42").unwrap().unwrap();
        assert_eq!(
            std::path::PathBuf::from(&f42.path),
            leg_ext_c,
            "legacy v2.6.4 --attach under projects/*/lines/* must stay external"
        );
        assert!(f42.is_attached);
        assert!(
            r41_a2.line_new("nest42", None, Some(&leg_ext_c.join("nested"))).is_err(),
            "overlap guard must protect legacy v2.6.4 --attach"
        );
        // (2) Symlink `lines/symatt42 -> ext` + `--attach ext` keeps explicit is_attached=true!
        #[cfg(unix)]
        {
            let ext_ws42 = r34_ext_root.join("ext-ws42");
            fs::create_dir_all(&ext_ws42).unwrap();
            let sym_managed = r41_b2.project_dir.join("lines/symatt42");
            std::os::unix::fs::symlink(&ext_ws42, &sym_managed).unwrap();
            let s42 = r41_b2.line_new("symatt42", None, Some(&ext_ws42)).unwrap();
            assert!(s42.is_attached, "explicit --attach must stay attached even when lines/<name> symlinks to it");
            assert_eq!(
                std::path::PathBuf::from(&r41_b2.get_line("symatt42").unwrap().unwrap().path),
                fs::canonicalize(&ext_ws42).unwrap()
            );
            // (3) Replacing deleted managed `lines/u42` with symlink to another project refuses `undo`!
            let u42 = r41_b2.line_new("u42", None, None).unwrap();
            r41_b2.line_delete("u42", false).unwrap();
            std::os::unix::fs::symlink(&r41_a2m, &u42.path).unwrap();
            assert!(r41_b2.undo().is_err(), "undo must refuse symlinked replacement of deleted managed line");
            let _ = fs::remove_file(&u42.path);
        }
        // (4) Legacy ambiguous relative line path fails closed on status!
        r41_b2
            .db
            .write(|tx| {
                tx.execute(
                    "UPDATE lines SET path = 'relative_bad', storage_id = NULL, is_attached = 0 WHERE name = 'feat42'",
                    [],
                )?;
                Ok(())
            })
            .unwrap();
        assert!(r41_b2.status("feat42").is_err(), "ambiguous relative path must fail closed");
        // (5) Moving a committed home repairs stale `.git/objects/info/alternates` and allows snap!
        let h42_a = tmp_home("r42-move-a");
        let h42_b = tmp_home("r42-move-b");
        let r42_m = Repo::init(&h42_a, "mvproj").unwrap();
        let r42_mm = std::path::PathBuf::from(r42_m.get_line(MAIN_LAYER).unwrap().unwrap().path);
        fs::write(r42_mm.join("a.txt"), "v1\n").unwrap();
        r42_m.commit(MAIN_LAYER, CommitOptions { message: "v1".into(), ..Default::default() }).unwrap();
        fs::rename(&h42_a, &h42_b).unwrap();
        let r42_m2 = Repo::open(&h42_b, "mvproj").unwrap();
        let r42_mm2 = std::path::PathBuf::from(r42_m2.get_line(MAIN_LAYER).unwrap().unwrap().path);
        fs::write(r42_mm2.join("a.txt"), "v2\n").unwrap();
        r42_m2
            .commit(MAIN_LAYER, CommitOptions { message: "v2 after home move".into(), ..Default::default() })
            .expect("snap must succeed after moving home");
        // (6) Undoing deletion of a FUSE line restores it as native (usable on disk)!
        let f_undo = r42_m2.line_new("f_undo", None, None).unwrap();
        r42_m2
            .db
            .write(|tx| {
                tx.execute("UPDATE lines SET mount_kind = 'fuse' WHERE name = 'f_undo'", [])?;
                Ok(())
            })
            .unwrap();
        r42_m2.line_delete("f_undo", true).unwrap();
        r42_m2.undo().unwrap();
        assert_eq!(
            r42_m2.get_line(&f_undo.name).unwrap().unwrap().mount_kind,
            "native",
            "undo of deleted FUSE line must restore as native"
        );
        r42_m2.status(&f_undo.name).expect("restored line must be immediately usable");
        // Round 43 regressions:
        // (1) Second undo does not flip a restored native line back to `fuse`!
        fs::write(r42_mm2.join("b.txt"), "b\n").unwrap();
        r42_m2.commit(MAIN_LAYER, CommitOptions { message: "main step".into(), ..Default::default() }).unwrap();
        r42_m2.undo().unwrap();
        assert_eq!(
            r42_m2.get_line(&f_undo.name).unwrap().unwrap().mount_kind,
            "native",
            "subsequent undo must preserve native mount_kind"
        );
        // (2) `line_delete` never deletes `lines/ws` when `is_attached=1` even if symlinked back!
        #[cfg(unix)]
        {
            let ext43 = r34_ext_root.join("ext43-att");
            fs::create_dir_all(&ext43).unwrap();
            r42_m2.line_new("att43", None, Some(&ext43)).unwrap();
            let fake_managed = r42_m2.project_dir.join("lines/att43");
            fs::rename(&ext43, &fake_managed).unwrap();
            std::os::unix::fs::symlink(&fake_managed, &ext43).unwrap();
            fs::create_dir_all(fake_managed.join(".layr-cache")).unwrap();
            fs::write(fake_managed.join(".layr-cache/only"), "KEEP").unwrap();
            r42_m2.line_delete("att43", false).unwrap();
            assert_eq!(
                fs::read_to_string(fake_managed.join(".layr-cache/only")).unwrap(),
                "KEEP",
                "is_attached=1 must never delete managed dir"
            );
            // (3) `probe_layr_project_db` returns Some(false) immediately on a FIFO (never hangs)!
            let fifo = r34_ext_root.join("meta.sqlite");
            if Command::new("mkfifo").arg(&fifo).status().is_ok_and(|s| s.success()) {
                assert_eq!(ProjectDb::probe_layr_project_db(&fifo), Some(false), "FIFO meta.sqlite must not hang probe");
                let _ = fs::remove_file(&fifo);
            }
        }
        // (4) Restoring a closed managed line refuses an occupied unrelated destination!
        let occ43 = r42_m2.line_new("occ43", None, None).unwrap();
        r42_m2.line_delete("occ43", false).unwrap();
        fs::create_dir_all(&occ43.path).unwrap();
        fs::write(std::path::Path::new(&occ43.path).join("unrelated.txt"), "KEEP").unwrap();
        assert!(r42_m2.undo().is_err(), "undo must refuse restoring closed managed line over occupied destination");
        // Round 44 regressions:
        // (1) Unchanged offline FUSE sibling & symlinked v2.6.4 `--attach` sibling never block `main` undo (Opus #2 Triggers A & B),
        //     and unchanged sibling's native Git staged edits survive `main` undo (Astra #1/#2)!
        let r44_f = r42_m2.line_new("fuse_sib44", None, None).unwrap();
        r42_m2
            .db
            .write(|tx| {
                tx.execute("UPDATE lines SET mount_kind = 'fuse' WHERE name = 'fuse_sib44'", [])?;
                Ok(())
            })
            .unwrap();
        let r44_dev = r42_m2.line_new("dev_sib44", None, None).unwrap();
        assert!(
            Command::new("git")
                .current_dir(&r44_dev.path)
                .args(["-c", "user.name=T", "-c", "user.email=t@e", "commit", "--allow-empty", "-m", "native"])
                .status()
                .unwrap()
                .success()
        );
        fs::write(std::path::Path::new(&r44_dev.path).join("staged.txt"), "STAGED\n").unwrap();
        assert!(Command::new("git").current_dir(&r44_dev.path).args(["add", "staged.txt"]).status().unwrap().success());
        #[cfg(unix)]
        {
            let real_att = r34_ext_root.join("real44");
            let link_att = r34_ext_root.join("link44");
            fs::create_dir_all(&real_att).unwrap();
            std::os::unix::fs::symlink(&real_att, &link_att).unwrap();
            r42_m2.line_new("link_sib44", None, Some(&real_att)).unwrap();
            r42_m2
                .db
                .write(|tx| {
                    tx.execute(
                        "UPDATE lines SET path = ?1, storage_id = NULL, is_attached = 0 WHERE name = 'link_sib44'",
                        rusqlite::params![link_att.to_string_lossy().to_string()],
                    )?;
                    Ok(())
                })
                .unwrap();
        }
        fs::write(r42_mm2.join("m44.txt"), "m\n").unwrap();
        r42_m2.commit(MAIN_LAYER, CommitOptions { message: "m44".into(), ..Default::default() }).unwrap();
        r42_m2.undo().expect("undo on main must succeed with offline FUSE & symlinked attach siblings");
        let dev_idx = String::from_utf8_lossy(
            &Command::new("git").current_dir(&r44_dev.path).args(["diff", "--cached", "--name-only"]).output().unwrap().stdout,
        )
        .to_string();
        assert!(dev_idx.contains("staged.txt"), "main undo must preserve unchanged sibling's native staged edits");
        let _ = r44_f;
        // (2) Symlinked `.git/objects/info/alternates` is refused on snap without overwriting external target!
        #[cfg(unix)]
        {
            let victim = r34_ext_root.join("alt-victim44.txt");
            fs::write(&victim, "KEEP_ME").unwrap();
            let alt_p = h42_b.join("projects/mvproj/common.git/objects/info/alternates");
            let original = fs::read(&alt_p).unwrap();
            fs::remove_file(&alt_p).unwrap();
            std::os::unix::fs::symlink(&victim, &alt_p).unwrap();
            fs::write(r42_mm2.join("m44b.txt"), "b\n").unwrap();
            assert!(
                r42_m2.commit(MAIN_LAYER, CommitOptions { message: "sym alt".into(), ..Default::default() }).is_err(),
                "snap must refuse symlinked alternates"
            );
            assert_eq!(fs::read_to_string(&victim).unwrap(), "KEEP_ME", "symlinked alternates target must never be overwritten");
            fs::remove_file(&alt_p).unwrap();
            fs::write(&alt_p, original).unwrap();
        }
        // (3) Restoring a closed `--attach` line fails closed when external dir is missing OR contains a linked `.git` file!
        let wt44 = r34_ext_root.join("wt44");
        fs::create_dir_all(&wt44).unwrap();
        r42_m2.line_new("wt44", None, Some(&wt44)).unwrap();
        r42_m2.line_delete("wt44", false).unwrap();
        fs::remove_dir_all(&wt44).unwrap();
        assert!(r42_m2.undo().is_err(), "undo must fail closed when external --attach dir is missing");
        fs::create_dir_all(&wt44).unwrap();
        fs::write(wt44.join(".git"), "gitdir: /nonexistent\n").unwrap();
        assert!(r42_m2.undo().is_err(), "undo must refuse restoring --attach over a linked .git file");
        // Round 45 regressions:
        // (1) Ref-name validation rejects path traversal and non-`refs/` names; symlinked parent dirs refused.
        let r45_home = tmp_home("r45-core");
        let r45 = Repo::init(&r45_home, "p45").unwrap();
        let r45_m = std::path::PathBuf::from(r45.get_line(MAIN_LAYER).unwrap().unwrap().path);
        fs::write(r45_m.join("a.txt"), "v1\n").unwrap();
        let c45_1 = r45.commit(MAIN_LAYER, CommitOptions { message: "v1".into(), ..Default::default() }).unwrap();
        assert!(r45.set_ref(MAIN_LAYER, "refs/tags/../../escape", &c45_1[0].oid, false).is_err());
        assert!(r45.set_ref(MAIN_LAYER, "../../escape", &c45_1[0].oid, false).is_err());
        assert!(r45.set_ref(MAIN_LAYER, "refs/heads/a/./b", &c45_1[0].oid, false).is_err());
        // Round 46: legacy v2.6.4 line/ref names (`fix:login`, `my task`, `release-candidate`) stay compatible,
        // and undoing the very first snap cleans `.git/index`!
        let r46_h = tmp_home("r46-first-undo");
        let r46 = Repo::init(&r46_h, "p46").unwrap();
        let r46_m = std::path::PathBuf::from(r46.get_line(MAIN_LAYER).unwrap().unwrap().path);
        fs::write(r46_m.join("first.txt"), "one\n").unwrap();
        r46.commit(MAIN_LAYER, CommitOptions { message: "first".into(), ..Default::default() }).unwrap();
        r46.undo().unwrap();
        assert!(
            !resolve_line_git_dir(&r46_m).unwrap().join("index").exists(),
            "undoing first snap back to unborn HEAD must remove stale .git/index"
        );
        fs::write(r46_m.join("v2.txt"), "two\n").unwrap();
        let c46 = r46.commit(MAIN_LAYER, CommitOptions { message: "v2".into(), ..Default::default() }).unwrap();
        let fix_l = r46.line_new("fix:login", None, None).expect("v2.6.4-style line name 'fix:login' must work");
        // Round 47: `snap` -> `undo` on legacy non-Git line names (`fix:login`, `my task`) must succeed,
        // `set_ref` accepts v2.6.4 names (`env/prod`, `release-candidate`), and strict push validation blocks `:` refspec injection!
        fs::write(std::path::Path::new(&fix_l.path).join("z.txt"), "z\n").unwrap();
        snap_msg(&r46, "fix:login", "fix commit");
        r46.undo().expect("undo on legacy 'fix:login' line must succeed");
        r46.set_ref(MAIN_LAYER, "env/prod", &c46[0].oid, false).expect("v2.6.4 ref 'env/prod' must work");
        r46.set_ref(MAIN_LAYER, "release-candidate", &c46[0].oid, false).expect("v2.6.4 ref 'release-candidate' must work");
        assert!(
            crate::git::validate_strict_git_ref_name("refs/tags/x:refs/heads/main").is_err(),
            "strict git push ref check must block ':' refspec injection"
        );
        fs::write(r46_m.join("v3.txt"), "three\n").unwrap();
        r46.commit(MAIN_LAYER, CommitOptions { message: "v3 with legacy refs".into(), ..Default::default() })
            .expect("snap must succeed with legacy v2.6.4 refs in DB");
        #[cfg(unix)]
        {
            // (2) Native line with symlinked `.git` is refused on both `snap` and `undo`; symlinked parent dir under `refs/` is refused.
            let f45 = r45.line_new("fuse45", None, None).unwrap();
            let ext_git = r45.registration_path(&f45).unwrap();
            let orig_gitfile = fs::read(std::path::Path::new(&f45.path).join(".git")).unwrap();
            fs::write(std::path::Path::new(&f45.path).join("b.txt"), "b\n").unwrap();
            snap_msg(&r45, "fuse45", "f45");
            fs::remove_file(std::path::Path::new(&f45.path).join(".git")).unwrap();
            std::os::unix::fs::symlink(&ext_git, std::path::Path::new(&f45.path).join(".git")).unwrap();
            assert!(r45.undo().is_err(), "native line with symlinked .git must still be refused");
            // Verify symlinked parent dir under `common.git/refs/` is refused by `write_git_ref_checked`:
            let sym_victim = r34_ext_root.join("ref-parent45");
            fs::create_dir_all(&sym_victim).unwrap();
            let bad_heads = r45.common_git().join("refs/evil");
            std::os::unix::fs::symlink(&sym_victim, &bad_heads).unwrap();
            assert!(crate::git::write_git_ref_checked(&r45.common_git(), "refs/evil/x", &c45_1[0].oid).is_err());
            let _ = fs::remove_file(&bad_heads);
            // Restore fuse45 `.git` gitfile so subsequent ops on r45 stay clean
            let _ = fs::remove_file(std::path::Path::new(&f45.path).join(".git"));
            fs::write(std::path::Path::new(&f45.path).join(".git"), &orig_gitfile).unwrap();
            r45.undo().unwrap();
        }
        // (3) Symlinked `common.git/objects/info/alternates` refuses BOTH `commit` AND `undo` BEFORE mutating DB!
        #[cfg(unix)]
        {
            let victim45 = r34_ext_root.join("alt45-keep.txt");
            fs::write(&victim45, "KEEP45").unwrap();
            let alt45 = r45.common_git().join("objects/info/alternates");
            let orig_alt = fs::read_to_string(&alt45).unwrap();
            fs::remove_file(&alt45).unwrap();
            std::os::unix::fs::symlink(&victim45, &alt45).unwrap();
            let head_before = r45.get_line(MAIN_LAYER).unwrap().unwrap().layer_heads[MAIN_LAYER].clone();
            fs::write(r45_m.join("c.txt"), "c\n").unwrap();
            assert!(r45.commit(MAIN_LAYER, CommitOptions { message: "c".into(), ..Default::default() }).is_err());
            assert_eq!(
                r45.get_line(MAIN_LAYER).unwrap().unwrap().layer_heads[MAIN_LAYER],
                head_before,
                "failed commit on symlinked alternates must not record commit in DB"
            );
            fs::remove_file(&alt45).unwrap();
            fs::write(&alt45, &orig_alt).unwrap();
            r45.commit(MAIN_LAYER, CommitOptions { message: "c".into(), ..Default::default() }).unwrap();
            let op_before_undo = r45.op_log(1).unwrap()[0].op_id.clone();
            fs::remove_file(&alt45).unwrap();
            std::os::unix::fs::symlink(&victim45, &alt45).unwrap();
            assert!(r45.undo().is_err());
            assert_eq!(
                r45.op_log(1).unwrap()[0].op_id,
                op_before_undo,
                "failed undo on symlinked alternates must not consume op_log"
            );
            assert_eq!(fs::read_to_string(&victim45).unwrap(), "KEEP45");
            fs::remove_file(&alt45).unwrap();
            fs::write(&alt45, &orig_alt).unwrap();
        }
        // (4) Unborn `git init -b other` with staged-only content is refused on `undo`!
        let t45 = r45.line_new("temp45", None, None).unwrap();
        fs::write(std::path::Path::new(&t45.path).join("t.txt"), "t\n").unwrap();
        snap_msg(&r45, "temp45", "t");
        fs::remove_file(std::path::Path::new(&t45.path).join(".git")).unwrap();
        assert!(Command::new("git").current_dir(&t45.path).args(["init", "-b", "other"]).status().unwrap().success());
        fs::write(std::path::Path::new(&t45.path).join("staged_only.txt"), "STAGED45").unwrap();
        assert!(Command::new("git").current_dir(&t45.path).args(["add", "staged_only.txt"]).status().unwrap().success());
        fs::remove_file(std::path::Path::new(&t45.path).join("staged_only.txt")).unwrap();
        assert!(r45.undo().is_err(), "undo must refuse discarding staged-only content in unborn git repo");
        // (5) Refresh never materializes `refs/stash/*`!
        r45.set_ref(MAIN_LAYER, "refs/stash/main/st1", &c45_1[0].oid, false).unwrap();
        fs::write(r45_m.join("d.txt"), "d\n").unwrap();
        r45.commit(MAIN_LAYER, CommitOptions { message: "d".into(), ..Default::default() }).unwrap();
        r45.undo().unwrap();
        assert!(!r45.common_git().join("refs/stash").exists(), "refresh must not materialize refs/stash/");
        // (6) Attached destination replaced by regular file fails undo BEFORE consuming op_log!
        let att45 = r34_ext_root.join("att45-file");
        fs::create_dir_all(&att45).unwrap();
        r45.line_new("att45", None, Some(&att45)).unwrap();
        r45.line_delete("att45", false).unwrap();
        fs::remove_dir_all(&att45).unwrap();
        fs::write(&att45, "not-a-dir").unwrap();
        let op_att = r45.op_log(1).unwrap()[0].op_id.clone();
        assert!(r45.undo().is_err(), "undo must fail when attached destination is a regular file");
        assert_eq!(r45.op_log(1).unwrap()[0].op_id, op_att, "failed undo on file-replaced attach must not consume op_log");

        let _ = r18_c;
    }

    /// Line `.git/config` files show the project git remotes (and `git.origin`), keep their other
    /// sections, and refuse a plain `git push`; a live FUSE line gets them in its native `.git`.
    #[test]
    fn line_git_config_shows_project_remotes() {
        let git = |dir: &Path, args: &[&str]| {
            let out = Command::new("git").arg("-C").arg(dir).args(args).output().unwrap();
            (out.status.success(), String::from_utf8_lossy(&out.stdout).into_owned())
        };
        let home = tmp_home("git-remotes");
        let repo = Repo::init(&home, "demo").unwrap();
        let main_dir = std::path::PathBuf::from(repo.get_line("main").unwrap().unwrap().path);
        fs::write(main_dir.join("a.txt"), "a\n").unwrap();
        snap_msg(&repo, "main", "a");
        let cfg_path = repo.common_git().join("config");
        // The line was made with no remote: its config is the older `[core]`-only file.
        assert!(!fs::read_to_string(&cfg_path).unwrap().contains("[remote"));
        assert_eq!(git(&main_dir, &["remote", "-v"]).1, "");
        assert!(git(&main_dir, &["config", "--local", "user.name", "Line Owner"]).0);

        let remote = |url: &str| RemotePolicyConfig {
            url: url.into(),
            priority: 50,
            caches: CacheSyncPolicy::Never,
            layers: vec!["main".into()],
            peer_id: None,
            auth_token: None,
            sync: SyncMode::Manual,
        };
        let mut cfg = repo.load_project_local_config().unwrap();
        cfg.remotes.insert("origin".into(), remote("git@github.com:org/app.git"));
        cfg.remotes.insert("studio".into(), remote("peer://100.77.236.71:7421"));
        cfg.remotes.insert("cloud".into(), remote("https://cloud.layr.ws/v2/p/app"));
        cfg.remotes.insert("leak".into(), remote("https://u:pw@example.com/app.git"));
        repo.save_repo_config(&cfg).unwrap();

        // The next sync of the line adds the remotes to the existing file.
        repo.refresh_line_git("main").unwrap();
        assert_eq!(
            git(&main_dir, &["remote", "-v"]).1,
            "origin\tgit@github.com:org/app.git (fetch)\norigin\tlayr-push-disabled://use-layr-push (push)\n"
        );
        assert_eq!(git(&main_dir, &["config", "user.name"]).1.trim(), "Line Owner");
        assert_eq!(git(&main_dir, &["config", "core.checkStat"]).1.trim(), "minimal");
        let (pushed, _) = git(&main_dir, &["push", "origin", "HEAD:refs/heads/main"]);
        assert!(!pushed, "a plain git push from a line folder must fail");

        // `git.origin` wins over the `origin` remote; a FUSE line's native `.git` gets it too.
        let sid = Repo::new_line_storage_id();
        let mount = home.join("fuse-mount");
        fs::create_dir_all(&mount).unwrap();
        let mut fuse = repo.get_line("main").unwrap().unwrap();
        fuse.name = "live".into();
        fuse.path = mount.to_string_lossy().into_owned();
        fuse.mount_kind = "fuse".into();
        fuse.storage_id = Some(sid);
        fuse.attached_ref = Some("refs/heads/live".into());
        let native_git = repo.prepare_fuse_git(&fuse).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&native_git, mount.join(".git")).unwrap();
        repo.register_fuse_line(&fuse).unwrap();
        assert_eq!(repo.line_git_dir(&fuse), native_git);
        assert!(git(&mount, &["remote", "-v"]).1.contains("git@github.com:org/app.git (fetch)"));

        let mut cfg = repo.load_project_local_config().unwrap();
        cfg.git.origin = Some("https://github.com/org/app.git".into());
        repo.save_repo_config(&cfg).unwrap();
        let mut changed = repo.sync_all_line_git_remotes().unwrap();
        changed.sort();
        assert_eq!(changed, vec!["live".to_string(), "main".to_string()]);
        for dir in [&main_dir, &mount] {
            assert_eq!(git(dir, &["remote", "get-url", "origin"]).1.trim(), "https://github.com/org/app.git");
        }
        assert!(repo.sync_all_line_git_remotes().unwrap().is_empty());

        // Removing the remotes removes the sections and leaves the rest of the file.
        repo.save_repo_config(&RepoConfig::default()).unwrap();
        repo.sync_all_line_git_remotes().unwrap();
        assert_eq!(git(&main_dir, &["remote", "-v"]).1, "");
        assert_eq!(git(&main_dir, &["config", "user.name"]).1.trim(), "Line Owner");
    }

    #[test]
    fn orphan_run_state_sweep_checks_run_lock_and_processes() {
        let home = tmp_home("run-state-sweep");
        let repo = Repo::init(&home, "p").unwrap();
        let pd = repo.project_dir.clone();
        for d in [
            "caches/run-gone/target",
            "vfs-state/run-gone",
            "git/run-gone.git",
            "caches/run-live/target",
            "caches/run-locked/target",
            "caches/run-busy/target",
            "runs/run-live",
        ] {
            fs::create_dir_all(pd.join(d)).unwrap();
        }
        fs::write(pd.join("caches/run-gone/target/a.o"), b"12345").unwrap();
        let lock = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(pd.join("runs/.run-locked.lock"))
            .unwrap();
        lock.try_lock().unwrap();
        let mut busy =
            std::process::Command::new("sleep").arg("30").current_dir(pd.join("caches/run-busy/target")).spawn().unwrap();
        let paths = |list: &[RunStateRemoved]| list.iter().map(|r| r.path.clone()).collect::<Vec<_>>();
        let gone = ["caches/run-gone", "git/run-gone.git", "vfs-state/run-gone"];

        // Inside the grace period nothing is a candidate for removal.
        let young = repo.sweep_orphan_run_state(std::time::Duration::from_secs(3600), false).unwrap();
        assert!(young.removed.is_empty());

        let dry = repo.sweep_orphan_run_state(std::time::Duration::ZERO, true).unwrap();
        assert!(dry.dry_run);
        let mut listed = paths(&dry.removed);
        listed.sort();
        assert_eq!(listed, gone);
        assert_eq!(dry.freed_bytes, 5);
        assert!(pd.join("caches/run-gone/target/a.o").is_file(), "dry run removes nothing");

        // A live line named `run-named` and an invalid `run-` name must not be swept.
        repo.line_new("run-named", None, None).unwrap();
        fs::create_dir_all(pd.join("caches/run-named")).unwrap();
        fs::create_dir_all(pd.join("caches/run-")).unwrap();

        let rep = repo.sweep_orphan_run_state(std::time::Duration::ZERO, false).unwrap();
        assert!(!rep.dry_run);
        let mut removed = paths(&rep.removed);
        removed.sort();
        assert_eq!(removed, gone);
        for p in gone {
            assert!(!pd.join(p).exists(), "{p} must be removed");
        }
        assert!(pd.join("caches/run-named").is_dir(), "line using run-named must be skipped");
        assert!(pd.join("caches/run-").is_dir(), "bare run- without id must be ignored");
        assert!(pd.join("caches/run-live/target").is_dir(), "a run that still exists is kept");
        let reason = |p: &str| rep.skipped.iter().find(|s| s.path == p).map(|s| s.reason.clone()).unwrap_or_default();
        assert!(reason("caches/run-locked").contains("run lock"), "{:?}", rep.skipped);
        assert!(pd.join("caches/run-locked/target").is_dir());
        assert!(reason("caches/run-busy").contains("in use: pid"), "{:?}", rep.skipped);
        assert!(pd.join("caches/run-busy/target").is_dir());

        let _ = busy.kill();
        let _ = busy.wait();
        drop(lock);
        let after = repo.sweep_orphan_run_state(std::time::Duration::ZERO, false).unwrap();
        let mut removed = paths(&after.removed);
        removed.sort();
        assert_eq!(removed, ["caches/run-busy", "caches/run-locked"]);
    }

    #[test]
    fn project_local_cache_limits_overlay_tracked_caches() {
        let home = tmp_home("cache-limits");
        let repo = Repo::init(&home, "p").unwrap();
        let main = repo.project_dir.join("lines/main");
        fs::write(main.join("layr.toml"), "[caches.cargo]\npath = \"target\"\nadapter = \"cargo\"\n").unwrap();
        let cfg = repo.load_effective_config(Some(&main)).unwrap();
        assert_eq!((cfg.caches["cargo"].history, cfg.caches["cargo"].limit_gb), (None, None));
        fs::write(repo.project_dir.join("layr.toml"), "[caches.cargo]\nlimit_gb = 50\n[caches.absent]\nhistory = 2\n").unwrap();
        let cfg = repo.load_effective_config(Some(&main)).unwrap();
        assert_eq!(cfg.caches["cargo"].path, "target");
        assert_eq!((cfg.caches["cargo"].history, cfg.caches["cargo"].limit_gb), (None, Some(50)));
        assert!(!cfg.caches.contains_key("absent"));
        // Writers keep the limits-only tables.
        let local = repo.load_project_local_config().unwrap();
        repo.save_repo_config(&local).unwrap();
        let text = fs::read_to_string(repo.project_dir.join("layr.toml")).unwrap();
        assert!(text.contains("limit_gb = 50") && text.contains("history = 2"), "{text}");
        assert!(!text.contains("path"), "{text}");
        // A limits-only table may not set anything else.
        fs::write(repo.project_dir.join("layr.toml"), "[caches.cargo]\nadapter = \"cargo\"\n").unwrap();
        let err = repo.load_effective_config(Some(&main)).unwrap_err();
        assert!(format!("{err:#}").contains("may only set `history` and `limit_gb`"), "{err:#}");
    }

    #[test]
    fn reused_line_name_never_inherits_stat_cache_rows() {
        let home = tmp_home("stat-cache-reuse");
        let repo = Repo::init(&home, "p").unwrap();
        let main_dir = repo.project_dir.join("lines/main");
        fs::write(main_dir.join("a.txt"), "AAAA\n").unwrap();
        snap_msg(&repo, "main", "init");
        let rows = |name: &str| -> i64 {
            repo.db
                .read(|c| Ok(c.query_row("SELECT count(*) FROM stat_cache WHERE line_name = ?1", [name], |r| r.get(0))?))
                .unwrap()
        };
        // Rows left under a name by an older layr, or a crash, never reach a new line of that name.
        repo.db.write(|tx| {
            tx.execute("INSERT INTO stat_cache(line_name, path, dev, ino, size, mtime_sec, mtime_nsec, ctime_sec, ctime_nsec, mode, git_oid)
                        VALUES('feat', 'a.txt', 1, 1, 5, 1, 0, 1, 0, 420, 'deadbeef')", [])?;
            Ok(())
        }).unwrap();
        assert_eq!(rows("feat"), 1);
        let feat = repo.line_new_with_options("feat", None, None, true).unwrap();
        let stale: i64 = repo
            .db
            .read(|c| {
                Ok(c.query_row("SELECT count(*) FROM stat_cache WHERE line_name = 'feat' AND git_oid = 'deadbeef'", [], |r| {
                    r.get(0)
                })?)
            })
            .unwrap();
        assert_eq!(stale, 0, "creating a line must drop rows of an earlier line with its name");

        // Closing the line drops the rows its scans stored.
        if let Some(dev) = crate::stat_cache::trusted_device(Path::new(&feat.path)) {
            // Move the clock past the checkout's last write, so its files are settled on coarse-tick kernels.
            assert!(crate::stat_cache::clock_marker(Path::new(&feat.path), dev, true).is_some());
            repo.workspace_changes("feat").unwrap();
            assert!(rows("feat") > 0, "a scan of a trusted workspace stores its stats");
        }
        repo.line_delete("feat", true).unwrap();
        assert_eq!(rows("feat"), 0, "closing a line must drop its stat-cache rows");

        // A scan on an untrusted filesystem drops rows stored while it was trusted.
        repo.db.write(|tx| {
            tx.execute("INSERT OR REPLACE INTO stat_cache(line_name, path, dev, ino, size, mtime_sec, mtime_nsec, ctime_sec, ctime_nsec, mode, git_oid)
                        VALUES('main', 'a.txt', 1, 1, 5, 1, 0, 1, 0, 420, 'deadbeef')", [])?;
            Ok(())
        }).unwrap();
        repo.drop_untrusted_stat_cache("main");
        assert_eq!(rows("main"), 0, "an untrusted scan must drop the line's stat keys");
    }

    #[test]
    fn fork_seeding_detects_mid_fork_edit_and_branch_private_layer_non_leak() {
        let home = tmp_home("fork-seed-safety");
        let repo = Repo::init(&home, "p").unwrap();
        let main_dir = repo.project_dir.join("lines/main");
        fs::write(main_dir.join("a.txt"), "AAAA\n").unwrap();
        snap_msg(&repo, "main", "init");

        // 1. Mid-fork edit during `prepare` must NOT be concealed by seeded stat_cache.
        let (feat, ()) = repo
            .create_native_line("feat", None, None, true, None, |rec| {
                fs::write(Path::new(&rec.path).join("a.txt"), "BBBB\n")?;
                Ok(())
            })
            .unwrap();
        // Verify `a.txt` was NOT seeded into stat_cache before `workspace_changes` runs.
        let seeded_a: Option<String> = repo
            .db
            .read(|conn| {
                use rusqlite::OptionalExtension;
                Ok(conn
                    .query_row("SELECT git_oid FROM stat_cache WHERE line_name = 'feat' AND path = 'a.txt'", [], |r| r.get(0))
                    .optional()?)
            })
            .unwrap();
        assert!(seeded_a.is_none(), "edited file must not be seeded in stat_cache: {seeded_a:?}");
        let changes = repo.workspace_changes(&feat.name).unwrap();
        let main_dirty: Vec<_> = changes.get("main").into_iter().flatten().map(|f| f.path.as_str()).collect();
        assert!(main_dirty.contains(&"a.txt"), "mid-fork edit must remain visible in status: {changes:?}");

        // 2. Topic line with branch-local private layer in committed layr.toml, deleted in worktree:
        // `fork --from-line topic` must NEVER persist `.secret`'s Git hash in destination stat_cache.
        let topic = repo.line_new_with_options("topic", None, None, true).unwrap();
        let topic_dir = Path::new(&topic.path);
        fs::write(topic_dir.join("layr.toml"), "[layers.sec]\nvisibility = \"private\"\npaths = [\".secret\"]\n").unwrap();
        snap_msg(&repo, "topic", "add sec layer");
        fs::remove_file(topic_dir.join("layr.toml")).unwrap();
        fs::write(topic_dir.join(".secret"), "top-secret-token\n").unwrap();
        let copy = repo.line_fork("topic", "copy").unwrap();
        let leaked: Option<String> = repo
            .db
            .read(|conn| {
                use rusqlite::OptionalExtension;
                Ok(conn
                    .query_row("SELECT git_oid FROM stat_cache WHERE line_name = ?1 AND path = '.secret'", [&copy.name], |r| {
                        r.get(0)
                    })
                    .optional()?)
            })
            .unwrap();
        assert!(leaked.is_none(), "branch-local private file hash leaked into stat_cache: {leaked:?}");

        // 3. Worktree `layr.toml` must stay inside the line root (reject escaping & dangling symlinks
        // while keeping in-tree relative symlinks working for repos that commit symlinked `layr.toml`).
        #[cfg(unix)]
        {
            let shared_toml = home.join("shared-layr.toml");
            fs::write(&shared_toml, "[layers.sympriv]\nvisibility = \"private\"\npaths = [\".symsecret\"]\n").unwrap();
            std::os::unix::fs::symlink(&shared_toml, topic_dir.join("layr.toml")).unwrap();
            assert!(
                repo.effective_layers_for_record(&topic).is_err(),
                "symlinked worktree layr.toml must fail closed in strict mode"
            );
            assert!(crate::RepoConfig::load(topic_dir).is_err(), "RepoConfig::load must refuse symlinked worktree layr.toml");
            let _ = fs::remove_file(topic_dir.join("layr.toml"));

            // Valid regular workspace layr.toml + dangling project layr.toml must STILL fail closed in strict mode!
            fs::write(topic_dir.join("layr.toml"), "[layers.sec]\nvisibility = \"private\"\npaths = [\".secret\"]\n").unwrap();
            std::os::unix::fs::symlink("/nonexistent/project-layr.toml", repo.project_dir.join("layr.toml")).unwrap();
            assert!(
                repo.effective_layers_for_record(&topic).is_err(),
                "dangling project layr.toml symlink must fail closed even when workspace layr.toml is regular"
            );
            let _ = fs::remove_file(repo.project_dir.join("layr.toml"));
            let _ = fs::remove_file(topic_dir.join("layr.toml"));

            // Dangling workspace layr.toml symlink must fail closed in strict mode.
            std::os::unix::fs::symlink("/nonexistent/layr.toml", topic_dir.join("layr.toml")).unwrap();
            assert!(repo.effective_layers_for_record(&topic).is_err(), "dangling workspace layr.toml symlink must fail closed");
            let _ = fs::remove_file(topic_dir.join("layr.toml"));

            // 4. Committed relative symlink `layr.toml -> config/shared.toml` pointing to valid
            // tracked TOML must resolve cleanly in strict fork and preserve encrypted routing.
            let sym_line = repo.line_new_with_options("symcommit", None, None, true).unwrap();
            let sym_dir = Path::new(&sym_line.path);
            fs::create_dir_all(sym_dir.join("config")).unwrap();
            fs::write(sym_dir.join("config/shared.toml"), "[layers.cpriv]\nvisibility = \"private\"\npaths = [\".csecret\"]\n")
                .unwrap();
            std::os::unix::fs::symlink("config/shared.toml", sym_dir.join("layr.toml")).unwrap();
            snap_msg(&repo, "symcommit", "commit relative symlink layr.toml");
            fs::write(sym_dir.join(".csecret"), "committed-symlink-secret\n").unwrap();
            let sym_refreshed = repo.get_line("symcommit").unwrap().unwrap();
            let committed_layers = repo
                .effective_layers_for_record(&sym_refreshed)
                .expect("committed relative layr.toml symlink must resolve in strict mode");
            assert!(committed_layers.iter().any(|l| l.name == "cpriv"), "committed relative symlink layer missing");
            let sym_fork = repo
                .line_fork("symcommit", "symcommit-fork")
                .expect("fork from line with committed relative layr.toml symlink must succeed");
            let leaked_sym: Option<String> = repo
                .db
                .read(|conn| {
                    use rusqlite::OptionalExtension;
                    Ok(conn
                        .query_row(
                            "SELECT git_oid FROM stat_cache WHERE line_name = ?1 AND path = '.csecret'",
                            [&sym_fork.name],
                            |r| r.get(0),
                        )
                        .optional()?)
                })
                .unwrap();
            assert!(leaked_sym.is_none(), "committed symlink private file leaked into stat_cache");

            // 5. Committed intermediate directory symlink (`layr.toml -> current/config.toml` where
            // `current -> configs/v1`) AND an exact 8-hop symlink chain must both resolve cleanly!
            let ind_line = repo.line_new_with_options("symdir", None, None, true).unwrap();
            let ind_dir = Path::new(&ind_line.path);
            fs::create_dir_all(ind_dir.join("configs/v1")).unwrap();
            fs::write(
                ind_dir.join("configs/v1/config.toml"),
                "[layers.dpriv]\nvisibility = \"private\"\npaths = [\".dsecret\"]\n",
            )
            .unwrap();
            std::os::unix::fs::symlink("configs/v1", ind_dir.join("current")).unwrap();
            std::os::unix::fs::symlink("current/config.toml", ind_dir.join("layr.toml")).unwrap();
            snap_msg(&repo, "symdir", "commit intermediate dir symlink layr.toml");
            let ind_refreshed = repo.get_line("symdir").unwrap().unwrap();
            let ind_layers = repo
                .effective_layers_for_record(&ind_refreshed)
                .expect("committed intermediate directory symlink layr.toml must resolve in strict mode");
            assert!(ind_layers.iter().any(|l| l.name == "dpriv"), "intermediate dir symlink layer missing");

            // Exact 8-hop chain: layr.toml -> h1 -> h2 -> h3 -> h4 -> h5 -> h6 -> h7 -> real.toml
            let hop_line = repo.line_new_with_options("sym8hop", None, None, true).unwrap();
            let hop_dir = Path::new(&hop_line.path);
            fs::write(hop_dir.join("real.toml"), "[layers.hpriv]\nvisibility = \"private\"\npaths = [\".hsecret\"]\n").unwrap();
            std::os::unix::fs::symlink("real.toml", hop_dir.join("h7")).unwrap();
            for i in (1..7).rev() {
                std::os::unix::fs::symlink(format!("h{}", i + 1), hop_dir.join(format!("h{i}"))).unwrap();
            }
            std::os::unix::fs::symlink("h1", hop_dir.join("layr.toml")).unwrap();
            snap_msg(&repo, "sym8hop", "commit 8-hop symlink layr.toml");
            let hop_refreshed = repo.get_line("sym8hop").unwrap().unwrap();
            let hop_layers =
                repo.effective_layers_for_record(&hop_refreshed).expect("valid 8-hop committed symlink chain must succeed");
            assert!(hop_layers.iter().any(|l| l.name == "hpriv"), "8-hop symlink layer missing");
        }
    }

    #[test]
    fn status_ahead_behind_matches_git_after_merging_main_into_line() {
        let home = tmp_home("ahead-after-land-main");
        let repo = Repo::init(&home, "p").unwrap();
        let main_dir = repo.project_dir.join("lines/main");

        // Build 30 commits on main (reproducing user bug: 30-commit main -> 32 ahead instead of 2).
        for i in 1..=30 {
            fs::write(main_dir.join("main.txt"), format!("m{i}\n")).unwrap();
            repo.commit("main", CommitOptions { message: format!("main {i}"), ..Default::default() }).unwrap();
            if i == 10 {
                let feat = repo.line_new("feat", None, None).unwrap();
                fs::write(Path::new(&feat.path).join("feat.txt"), "f1\n").unwrap();
                snap_msg(&repo, "feat", "feat 1");
            }
        }

        // Merge `main` (at m30) into `feat`: feat now has 2 own commits (feat 1 + merge commit), 0 behind.
        let merged = repo.merge("feat", "main").unwrap();
        assert!(!merged.has_conflicts);

        let st1 = repo.status("feat").unwrap();
        assert_eq!(st1.base_ahead, 2, "after merging 30-commit main into feat, ahead must be 2, not 32: {st1:?}");
        assert_eq!(st1.base_behind, 0);
        assert_eq!(st1.ahead_commits.len(), 2);

        // Advance `main` by 5 more commits and add 1 more commit on `feat` -> 3 ahead, 5 behind.
        for i in 31..=35 {
            fs::write(main_dir.join("main.txt"), format!("m{i}\n")).unwrap();
            repo.commit("main", CommitOptions { message: format!("main {i}"), ..Default::default() }).unwrap();
        }
        let feat_dir = repo.project_dir.join("lines/feat");
        fs::write(feat_dir.join("feat.txt"), "f2\n").unwrap();
        snap_msg(&repo, "feat", "feat 2");

        let st2 = repo.status("feat").unwrap();
        assert_eq!(st2.base_ahead, 3, "expected 3 ahead after 2nd merge+commit");
        assert_eq!(st2.base_behind, 5, "expected 5 behind after 5 new main commits");

        // Cross-check directly against `git rev-list --left-right --count` on feat's .git!
        let main_head = repo.resolve_exact_rev(Some("main"), "main", "@").unwrap();
        let feat_head = repo.resolve_exact_rev(Some("feat"), "main", "@").unwrap();
        let out = std::process::Command::new("git")
            .args(["rev-list", "--left-right", "--count", &format!("{main_head}...{feat_head}")])
            .current_dir(&feat_dir)
            .output()
            .unwrap();
        assert!(out.status.success(), "git rev-list failed: {}", String::from_utf8_lossy(&out.stderr));
        let parts: Vec<usize> = String::from_utf8_lossy(&out.stdout).split_whitespace().map(|s| s.parse().unwrap()).collect();
        assert_eq!(parts, vec![st2.base_behind, st2.base_ahead], "layr ahead/behind must match git rev-list");

        // Second merge of `main` into `feat` (multiple merges): ahead=4, behind=0.
        let merged2 = repo.merge("feat", "main").unwrap();
        assert!(!merged2.has_conflicts);
        let st3 = repo.status("feat").unwrap();
        assert_eq!((st3.base_ahead, st3.base_behind), (4, 0));

        // Clock-skewed merge DAG: B has older timestamp (50) than its parent X (900) and R0..R15 (100..115).
        // M = merge(R15, B), H = merge(F1, B) where F1 -> X -> R0.
        // X is reachable from M via B, so ahead(H, M) must be 2 ({H, F1}), NOT 3, matching git rev-list.
        let tree_oid =
            std::process::Command::new("git").args(["rev-parse", "HEAD^{tree}"]).current_dir(&main_dir).output().unwrap();
        let tree = String::from_utf8_lossy(&tree_oid.stdout).trim().to_string();
        let mk_commit = |parents: &[&str], ts: i64, msg: &str| -> String {
            let mut cmd = std::process::Command::new("git");
            cmd.args(["commit-tree", &tree, "-m", msg])
                .current_dir(&main_dir)
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@t")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@t")
                .env("GIT_AUTHOR_DATE", format!("@{ts} +0000"))
                .env("GIT_COMMITTER_DATE", format!("@{ts} +0000"));
            for p in parents {
                cmd.args(["-p", p]);
            }
            let out = cmd.output().unwrap();
            assert!(out.status.success(), "commit-tree failed: {}", String::from_utf8_lossy(&out.stderr));
            let oid = String::from_utf8_lossy(&out.stdout).trim().to_string();
            let pj = serde_json::to_string(&parents).unwrap();
            let conn = repo.db.connect().unwrap();
            conn.execute(
                "INSERT INTO commits(oid, layer, change_id, parents_json, tree_id, author, message_blob, timestamp) \
                 VALUES(?1, 'main', ?1, ?2, ?3, 't <t@t>', ?4, ?5)",
                rusqlite::params![oid, pj, tree, msg.as_bytes(), ts],
            )
            .unwrap();
            oid
        };
        let mut r = mk_commit(&[], 100, "R0");
        let r0 = r.clone();
        for i in 1..=15 {
            r = mk_commit(&[&r], 100 + i, &format!("R{i}"));
        }
        let x = mk_commit(&[&r0], 900, "X");
        let b = mk_commit(&[&x], 50, "B-skew");
        let f1 = mk_commit(&[&x], 950, "F1");
        let h = mk_commit(&[&f1, &b], 1000, "H");
        let m = mk_commit(&[&r, &b], 1000, "M");
        {
            let conn = repo.db.connect().unwrap();
            conn.execute(
                "UPDATE refs SET target_oid = ?1 WHERE layer = 'main' AND name = 'refs/heads/main'",
                rusqlite::params![m],
            )
            .unwrap();
            conn.execute(
                "UPDATE lines SET layer_heads_json = ?1 WHERE name = 'main'",
                rusqlite::params![format!(r#"{{"main":"{m}"}}"#)],
            )
            .unwrap();
            conn.execute(
                "UPDATE lines SET layer_heads_json = ?1 WHERE name = 'feat'",
                rusqlite::params![format!(r#"{{"main":"{h}"}}"#)],
            )
            .unwrap();
        }
        let skew_out = std::process::Command::new("git")
            .args(["rev-list", "--left-right", "--count", &format!("{m}...{h}")])
            .current_dir(&main_dir)
            .output()
            .unwrap();
        let skew_git: Vec<usize> =
            String::from_utf8_lossy(&skew_out.stdout).split_whitespace().map(|s| s.parse().unwrap()).collect();
        let st_skew = repo.status("feat").unwrap();
        assert_eq!(
            (st_skew.base_behind, st_skew.base_ahead),
            (skew_git[0], skew_git[1]),
            "clock-skewed DAG ahead/behind must exactly match git rev-list"
        );
        assert_eq!(st_skew.base_ahead, 2, "X is reachable from M through clock-skewed B");
    }

    #[test]
    fn pickaxe_limit_stops_before_missing_older_blob_or_parent() {
        let home = tmp_home("pickaxe-early-stop");
        let repo = Repo::init(&home, "p").unwrap();
        let main_dir = repo.project_dir.join("lines/main");

        // Linear c0..c6 with NEEDLE count [0, 0, 0, 1, 2, 2, 2]: matches are c4 and c3.
        // c6 and c5 are non-matches (so batch_target ramps from 2 -> 4 while c4 & c3 sit pending!).
        let bodies = ["a0\n", "a1\n", "a2\n", "NEEDLE\n", "NEEDLE\nNEEDLE\n", "NEEDLE\nNEEDLE\nx\n", "NEEDLE\nNEEDLE\ny\n"];
        let mut oids = Vec::new();
        for (i, body) in bodies.iter().enumerate() {
            fs::write(main_dir.join("f.txt"), body).unwrap();
            oids.push(
                repo.commit("main", CommitOptions { message: format!("c{i}"), ..Default::default() }).unwrap()[0].oid.clone(),
            );
        }
        // 1) Corrupt c1's parents_json (Opus B1 reproducer): `-S NEEDLE -n 2` must flush pending [c4, c3] before failing!
        {
            let conn = repo.db.connect().unwrap();
            conn.execute("UPDATE commits SET parents_json = '{corrupt' WHERE oid = ?1", rusqlite::params![oids[1]]).unwrap();
        }
        let found2 = repo.log_first_parent_filtered(&oids[6], "main", 2, None, None, None, None, &[], Some("NEEDLE")).unwrap();
        assert_eq!(found2.iter().map(|c| c.oid.as_str()).collect::<Vec<_>>(), vec![oids[4].as_str(), oids[3].as_str()]);

        // 2) Corrupt c2's tree object while c5 is nonmatch and c4 is match with `--path f.txt -n 1` (Astra R2 #1):
        //    starting at c5: batch 1 (size 1) checks c5 (nonmatch) -> batch_target ramps to 2 -> c4 sits pending
        //    while c3's parent c2 fails `resolve_git_path_cached` -> pending c4 MUST flush and satisfy `-n 1`!
        let c2_tree = layr_objects::GitOid::from_hex(&repo.get_commit(&oids[2]).unwrap().unwrap().tree_id).unwrap();
        fs::remove_file(repo.pool.git_path(&c2_tree)).unwrap();
        let found_path = repo
            .log_first_parent_filtered(&oids[5], "main", 1, None, None, None, None, &["f.txt".into()], Some("NEEDLE"))
            .unwrap();
        assert_eq!(found_path.iter().map(|c| c.oid.as_str()).collect::<Vec<_>>(), vec![oids[4].as_str()]);
    }

    #[test]
    fn prune_corrupt_cache_entries_and_disk_quota_helpers() {
        use std::collections::{BTreeMap, HashSet};
        use std::time::Duration;
        let home = std::env::temp_dir().join(format!("layr-corrupt-cache-gc-{}", uuid::Uuid::now_v7()));
        fs::create_dir_all(&home).unwrap();
        let repo = Repo::init(&home, "app").unwrap();
        let good_chunk = repo.pool.put_blob(b"good-chunk-bytes").unwrap();
        let good_manifest = repo.pool.put_chunked_manifest(16, vec![good_chunk]).unwrap();
        let mut good_entries = BTreeMap::new();
        good_entries.insert(
            "image.erofs".to_string(),
            layr_objects::TreeEntry {
                name: "image.erofs".into(),
                kind: layr_objects::EntryKind::File,
                object_id: Some(good_manifest),
                git_oid: None,
                mode: 0o644,
                size: 16,
                mtime: 1,
                mtime_nsec: 0,
                epoch_mtime: false,
                symlink_target: None,
            },
        );
        let good_tree = repo.pool.put_blob(&layr_objects::Tree { entries: good_entries }.encode().unwrap()).unwrap();

        let bad_chunk = repo.pool.put_blob(b"bad-chunk-to-delete").unwrap();
        let bad_manifest = repo.pool.put_chunked_manifest(19, vec![bad_chunk]).unwrap();
        let mut bad_entries = BTreeMap::new();
        bad_entries.insert(
            "image.erofs".to_string(),
            layr_objects::TreeEntry {
                name: "image.erofs".into(),
                kind: layr_objects::EntryKind::File,
                object_id: Some(bad_manifest),
                git_oid: None,
                mode: 0o644,
                size: 19,
                mtime: 1,
                mtime_nsec: 0,
                epoch_mtime: false,
                symlink_target: None,
            },
        );
        let bad_tree = repo.pool.put_blob(&layr_objects::Tree { entries: bad_entries }.encode().unwrap()).unwrap();
        // Simulate a missing chunk on disk + an unreferenced orphan blob.
        fs::remove_file(repo.pool.blob_path(&bad_chunk)).unwrap();
        let orphan = repo.pool.put_blob(b"orphan-blob").unwrap();

        let old_ts = now_unix() - 3600;
        repo.db.write(|tx| {
            tx.execute(
                "INSERT INTO cache_entries(commit_oid, cache_name, os, arch, toolchain, tree_id, baseline_mtime, bytes, created_at, last_used_at)
                 VALUES('aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', 'target-erofs', 'linux', 'aarch64', 'rustc-1', ?1, 1, 100, ?2, ?2),
                       ('bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb', 'target-erofs', 'linux', 'aarch64', 'rustc-1', ?3, 1, 100, ?4, ?4)",
                rusqlite::params![good_tree.to_hex(), old_ts + 10, bad_tree.to_hex(), old_ts],
            )?;
            tx.execute(
                "INSERT INTO action_cache(key, object_id, bytes, created_at, last_used_at)
                 VALUES('a1', ?1, 50, 10, 10), ('a2', ?1, 60, 20, 20), ('a3', ?1, 70, 30, 30)",
                rusqlite::params![good_chunk.to_hex()],
            )?;
            Ok(())
        }).unwrap();

        // Fail-closed GC skips blob sweep while bad_tree is referenced.
        let stalled = Repo::gc_all_projects(&home, Duration::ZERO).unwrap();
        assert_eq!(stalled.scanned_objects, 0);

        // Self-healing prunes bad_tree while preserving good_tree; subsequent GC sweeps orphan + bad_manifest + bad_tree.
        let pruned = Repo::prune_corrupt_cache_entries(&home, Duration::from_secs(600), &HashSet::new()).unwrap();
        assert_eq!(pruned, 1);
        let healed = Repo::gc_all_projects(&home, Duration::ZERO).unwrap();
        assert!(healed.scanned_objects > 0 && !repo.pool.has_blob(&orphan), "{healed:?}");
        assert!(repo.pool.has_blob(&good_tree) && repo.pool.has_blob(&good_chunk));

        // LRU action cache budget trims oldest entries (a1, a2) leaving a3 (70 bytes <= 100).
        assert_eq!(repo.db.prune_action_cache_to_bytes(100).unwrap(), 2);
        // Only 1 cache_entries row remains -> prune_oldest_cache_entry_keeping_one keeps it!
        assert!(!repo.db.prune_oldest_cache_entry_keeping_one().unwrap());
        let _ = fs::remove_dir_all(&home);
    }

    /// Layr writes a live line's `.git` link from the uncanonicalized project dir. A LAYR_HOME
    /// reached through a symlink (macOS `/var` -> `/private/var`) must still count as online,
    /// while a link to another mirror name or another directory stays offline.
    #[test]
    #[cfg(unix)]
    fn vfs_offline_accepts_managed_git_link_through_symlinked_home() {
        let real = tmp_home("vfs-offline-real");
        // `remove_dir_all` on a symlink removes only the link, so dropping `alias` never touches `real`.
        let alias = TempDir(real.with_file_name(format!("{}-alias", real.file_name().unwrap().to_string_lossy())));
        std::os::unix::fs::symlink(&*real, &*alias).unwrap();
        let repo = Repo::init(&alias, "demo").unwrap();
        repo.line_new("live", None, None).unwrap();
        repo.db
            .write(|tx| {
                tx.execute("UPDATE lines SET mount_kind = 'fuse', is_attached = 1 WHERE name = 'live'", [])?;
                Ok(())
            })
            .unwrap();
        let line = repo.get_line("live").unwrap().unwrap();
        let root = Path::new(&line.path);
        let mirror = repo.registration_path(&line).unwrap();
        assert!(mirror.starts_with(&*alias), "project dir must keep the symlinked spelling: {}", mirror.display());
        let relink = |target: &Path| {
            let _ = fs::remove_file(root.join(".git"));
            std::os::unix::fs::symlink(target, root.join(".git")).unwrap();
        };
        relink(&mirror);
        assert!(!repo.vfs_offline(&line), "link written through the symlinked home must be online");
        relink(&fs::canonicalize(&mirror).unwrap());
        assert!(!repo.vfs_offline(&line), "canonical link must be online");
        relink(&mirror.with_file_name("other.git"));
        assert!(repo.vfs_offline(&line), "link to another mirror name must be offline");
        let foreign = real.join("foreign/git");
        fs::create_dir_all(&foreign).unwrap();
        relink(&foreign.join(format!("{}.git", line.storage_key())));
        assert!(repo.vfs_offline(&line), "link to a directory outside the project must be offline");
        // A foreign symlink that resolves to the mirror is still a foreign link.
        std::os::unix::fs::symlink(&mirror, foreign.join("via.git")).unwrap();
        relink(&foreign.join("via.git"));
        assert!(repo.vfs_offline(&line), "foreign symlink to the mirror must be offline");
        // A missing mirror still counts as online; a mirror that is itself a symlink does not.
        let moved = real.join("moved.git");
        fs::rename(&mirror, &moved).unwrap();
        relink(&mirror);
        assert!(!repo.vfs_offline(&line), "missing mirror must still count as online");
        std::os::unix::fs::symlink(&moved, &mirror).unwrap();
        assert!(repo.vfs_offline(&line), "mirror that is a symlink must be offline");
        // `file_name()`/`parent()` ignore a trailing `/` or `/.`, but lstat on that spelling follows the final symlink.
        for suffix in ["/", "/."] {
            relink(Path::new(&format!("{}{suffix}", mirror.display())));
            assert!(repo.vfs_offline(&line), "symlinked mirror linked as `{suffix}` must be offline");
        }
    }
    /// A scan records write activity only under the generation it started from. A layr write
    /// (`note_workspace_write_tx`), a `stash pop` or a `commit` plus `undo` after the scan started
    /// makes its result stale, even when the line ends on the same heads and the same record.
    #[test]
    fn a_stale_write_activity_scan_loses_to_a_newer_generation() {
        let home = tmp_home("activity-gen");
        let repo = Repo::init(&home, "demo").unwrap();
        let main = std::path::PathBuf::from(repo.get_line("main").unwrap().unwrap().path);
        fs::write(main.join("a.txt"), "one\n").unwrap();
        let base = snap_msg(&repo, "main", "base")[0].oid.clone();
        let at = |line: &str| {
            repo.db
                .read(|c| {
                    Ok(c.query_row("SELECT write_activity_at FROM lines WHERE name = ?1", [line], |r| {
                        r.get::<_, Option<i64>>(0)
                    })?)
                })
                .unwrap()
        };
        let record = |line: &str, rec: &LineRecord| {
            repo.db.write(|tx| Repo::record_write_activity_tx(tx, rec, WriteActivity::Recorded(0))).map(|()| at(line)).unwrap()
        };
        let cases: [(&str, &dyn Fn(&str, &Path)); 3] = [
            ("note", &|l, _| repo.db.write(|tx| Repo::note_workspace_write_tx(tx, l)).unwrap()),
            ("stash pop", &|l, _| {
                repo.stash_pop(l, None).unwrap();
            }),
            ("commit + undo", &|l, dir| {
                fs::write(dir.join("a.txt"), "three\n").unwrap();
                snap_msg(&repo, l, "three");
                repo.undo().unwrap();
            }),
        ];
        for (i, (case, op)) in cases.into_iter().enumerate() {
            let name = format!("gen-{i}");
            let dir = std::path::PathBuf::from(repo.line_new(&name, Some(&base), None).unwrap().path);
            if case == "stash pop" {
                fs::write(dir.join("a.txt"), "two\n").unwrap();
                repo.stash_push(&name, None).unwrap();
            }
            // An upgraded line: nothing recorded. A scan of its clean files would record `0`.
            repo.db
                .write(|tx| {
                    tx.execute("UPDATE lines SET write_activity_at = NULL WHERE name = ?1", [&name])?;
                    Ok(())
                })
                .unwrap();
            let stale = repo.get_line(&name).unwrap().unwrap();
            op(&name, &dir);
            let fresh = repo.get_line(&name).unwrap().unwrap();
            assert_eq!(
                (fresh.layer_heads == stale.layer_heads, fresh.write_activity),
                (true, WriteActivity::Unrecorded),
                "{case}"
            );
            assert_eq!(record(&name, &stale), None, "{case}: a scan from before must not record");
            assert_eq!(record(&name, &fresh), Some(0), "{case}: a scan from after records");
        }
    }

    /// `stash pop` marks the line active before its first write, so a write that fails halfway
    /// never leaves fresh files behind a stale `0`.
    #[cfg(unix)]
    #[test]
    fn a_stash_pop_that_fails_mid_write_still_marks_the_line_active() {
        use std::os::unix::fs::PermissionsExt;
        let home = tmp_home("activity-partial");
        let repo = Repo::init(&home, "demo").unwrap();
        let main = std::path::PathBuf::from(repo.get_line("main").unwrap().unwrap().path);
        fs::create_dir_all(main.join("ro")).unwrap();
        fs::write(main.join("a.txt"), "one\n").unwrap();
        fs::write(main.join("ro/b.txt"), "one\n").unwrap();
        let base = snap_msg(&repo, "main", "base")[0].oid.clone();
        let dir = std::path::PathBuf::from(repo.line_new("partial", Some(&base), None).unwrap().path);
        fs::write(dir.join("a.txt"), "two\n").unwrap();
        fs::write(dir.join("ro/b.txt"), "two\n").unwrap();
        repo.stash_push("partial", None).unwrap();
        assert_eq!(repo.get_line("partial").unwrap().unwrap().write_activity, WriteActivity::Recorded(0));
        let start = now_unix();
        fs::set_permissions(dir.join("ro"), fs::Permissions::from_mode(0o555)).unwrap();
        let popped = repo.stash_pop("partial", None);
        fs::set_permissions(dir.join("ro"), fs::Permissions::from_mode(0o755)).unwrap();
        assert!(popped.is_err(), "the write into the read-only folder must fail");
        assert_eq!(fs::read_to_string(dir.join("a.txt")).unwrap(), "two\n", "the first file was written");
        let activity = repo.get_line("partial").unwrap().unwrap().write_activity;
        assert!(matches!(activity, WriteActivity::Recorded(at) if at >= start), "{activity:?}");
    }

    #[test]
    fn layer_create_rejects_dir_pattern_and_fetch_only_keeps_main() {
        let home = tmp_home("stress-p2-p4");
        let repo = Repo::init(&home, "demo").unwrap();
        let main_dir = std::path::PathBuf::from(repo.get_line("main").unwrap().unwrap().path);
        fs::create_dir_all(main_dir.join("secrets")).unwrap();
        fs::write(main_dir.join("README.md"), "base\n").unwrap();
        snap_msg(&repo, "main", "base");

        // N1: trailing slash or existing directory name without glob chars must fail with `/**` hint.
        let err1 = repo.create_private_layer("sec1", vec!["secrets/".into()]).unwrap_err().to_string();
        assert!(err1.contains("secrets/**"), "expected secrets/** hint: {err1}");
        let err2 = repo.create_private_layer("sec2", vec!["secrets".into()]).unwrap_err().to_string();
        assert!(err2.contains("secrets/**"), "expected secrets/** hint: {err2}");
        repo.create_private_layer("sec", vec!["secrets/**".into()]).unwrap();

        // K10 + K1: fetch-only must not move refs/heads/main; pull must reject commits touching private paths.
        let bare = tmp_home("stress-p2-bare");
        assert!(crate::git::clean_git_cmd().args(["init", "--bare", "-b", "main"]).arg(&bare).status().unwrap().success());
        let url = format!("file://{}", bare.display());
        let base_oid = repo.get_ref("main", "refs/heads/main").unwrap().unwrap().target_oid;
        repo.push_layer_to_git_remote_with_lease(MAIN_LAYER, &url, "main", None).unwrap();

        let ext = tmp_home("stress-p2-ext");
        assert!(crate::git::clean_git_cmd().args(["clone", &url]).arg(&ext).status().unwrap().success());
        for args in [vec!["config", "user.name", "T"], vec!["config", "user.email", "t@t"]] {
            assert!(crate::git::clean_git_cmd().current_dir(&ext).args(args).status().unwrap().success());
        }
        fs::write(ext.join("README.md"), "clean upstream\n").unwrap();
        assert!(crate::git::clean_git_cmd().current_dir(&ext).args(["commit", "-am", "clean"]).status().unwrap().success());
        assert!(crate::git::clean_git_cmd().current_dir(&ext).args(["push", "origin", "main"]).status().unwrap().success());
        let clean_tip =
            String::from_utf8(crate::git::clean_git_cmd().current_dir(&ext).args(["rev-parse", "HEAD"]).output().unwrap().stdout)
                .unwrap()
                .trim()
                .to_string();

        repo.fetch_only_from_git_remote_stats("origin", &url, "main").unwrap();
        assert_eq!(repo.get_ref("main", "refs/remotes/origin/main").unwrap().unwrap().target_oid, clean_tip);
        assert_eq!(repo.get_ref("main", "refs/heads/main").unwrap().unwrap().target_oid, base_oid, "fetch-only moved local main");

        // Now push a poisoned commit touching `secrets/evil.txt` and ensure pull rejects advancing main (K1).
        fs::create_dir_all(ext.join("secrets")).unwrap();
        fs::write(ext.join("secrets/evil.txt"), "leak\n").unwrap();
        assert!(crate::git::clean_git_cmd().current_dir(&ext).args(["add", "secrets/evil.txt"]).status().unwrap().success());
        assert!(crate::git::clean_git_cmd().current_dir(&ext).args(["commit", "-m", "poison"]).status().unwrap().success());
        assert!(crate::git::clean_git_cmd().current_dir(&ext).args(["push", "origin", "main"]).status().unwrap().success());

        let pull_err = repo.fetch_from_git_remote_stats(Some("origin"), &url, "main").unwrap_err().to_string();
        assert!(
            pull_err.contains("secrets/evil.txt") || pull_err.contains("encrypted layer"),
            "pull must reject private path: {pull_err}"
        );
        assert_eq!(repo.get_ref("main", "refs/heads/main").unwrap().unwrap().target_oid, base_oid);

        // Pulling from a remote that is BEHIND local main (e.g. local main committed a private layer
        // in layr.toml not yet pushed) must be a clean no-op, NOT a K1 error!
        let bare2 = tmp_home("stress-p2-bare-behind");
        assert!(crate::git::clean_git_cmd().args(["init", "--bare", "-b", "main"]).arg(&bare2).status().unwrap().success());
        let url2 = format!("file://{}", bare2.display());
        repo.push_layer_to_git_remote_with_lease(MAIN_LAYER, &url2, "main", None).unwrap();
        snap_msg(&repo, "main", "commit layr.toml with sec locally");
        let ahead_oid = repo.get_ref("main", "refs/heads/main").unwrap().unwrap().target_oid;
        repo.fetch_from_git_remote_stats(Some("origin"), &url2, "main").unwrap();
        assert_eq!(repo.get_ref("main", "refs/heads/main").unwrap().unwrap().target_oid, ahead_oid);
    }

    #[test]
    fn concurrent_lands_never_report_false_native_git_head_drift() {
        let home = tmp_home("concurrent-land-lock");
        let repo = Repo::init(&home, "app").unwrap();
        let main_dir = std::path::PathBuf::from(&repo.get_line("main").unwrap().unwrap().path);
        fs::write(main_dir.join("base.txt"), "base\n").unwrap();
        snap_msg(&repo, "main", "base");
        repo.line_fork("main", "integ").unwrap();

        for i in 1..=4 {
            let name = format!("w{i}");
            let line = repo.line_fork("integ", &name).unwrap();
            fs::write(std::path::PathBuf::from(&line.path).join(format!("f{i}.txt")), format!("v{i}\n")).unwrap();
            snap_msg(&repo, &name, &format!("add f{i}"));
        }

        let barrier = std::sync::Arc::new(std::sync::Barrier::new(4));
        std::thread::scope(|s| {
            let handles: Vec<_> = (1..=4)
                .map(|i| {
                    let b = barrier.clone();
                    let r = &repo;
                    s.spawn(move || {
                        let src = format!("w{i}");
                        b.wait();
                        for _ in 0..16 {
                            let res = r.prepare_merge_candidate("integ", &src).and_then(|prep| r.finish_prepared_merge(prep));
                            match res {
                                Ok(_) => return Ok(()),
                                Err(e) if e.is::<crate::repo::MergeTargetChanged>() => continue,
                                Err(e) => return Err(format!("{e:#}")),
                            }
                        }
                        Err("exceeded retry bound".into())
                    })
                })
                .collect();
            for h in handles {
                let res = h.join().unwrap();
                assert!(res.is_ok(), "concurrent land must retry MergeTargetChanged, never drift: {res:?}");
            }
        });

        let integ = repo.get_line("integ").unwrap().unwrap();
        repo.check_line_git_head_synced(&integ).unwrap();
        for i in 1..=4 {
            assert_eq!(
                fs::read_to_string(std::path::PathBuf::from(&integ.path).join(format!("f{i}.txt"))).unwrap(),
                format!("v{i}\n")
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn unix_backslash_filename_round_trips_without_splitting() {
        let home = tmp_home("unix-backslash-fn");
        let repo = Repo::init(&home, "app").unwrap();
        let main_dir = std::path::PathBuf::from(&repo.get_line("main").unwrap().unwrap().path);
        fs::create_dir_all(main_dir.join("docs")).unwrap();
        fs::write(main_dir.join("docs").join("back\\slash.txt"), "bs\n").unwrap();
        snap_msg(&repo, "main", "add literal backslash file");
        assert!(
            repo.status("main").unwrap().changes_by_layer.is_empty(),
            "status must stay clean after committing literal backslash"
        );
        let chk = repo.line_fork("main", "chk").unwrap();
        let chk_dir = std::path::PathBuf::from(&chk.path);
        assert_eq!(fs::read_to_string(chk_dir.join("docs").join("back\\slash.txt")).unwrap(), "bs\n");
        assert!(!chk_dir.join("docs/back/slash.txt").exists(), "backslash must not split into a subdirectory on Unix");
    }

    #[cfg(unix)]
    #[test]
    fn merge_divergent_symlinks_and_modify_delete_preserve_content() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let home = tmp_home("merge-sym-moddel");
        let repo = Repo::init(&home, "app").unwrap();
        let main_dir = std::path::PathBuf::from(&repo.get_line("main").unwrap().unwrap().path);

        symlink("target-base", main_dir.join("link")).unwrap();
        fs::write(main_dir.join("chmod.sh"), "echo hello\n").unwrap();
        fs::write(main_dir.join("append.txt"), "line1\n").unwrap();
        snap_msg(&repo, "main", "base");

        let side = repo.line_fork("main", "side").unwrap();
        let side_dir = std::path::PathBuf::from(&side.path);

        // main: change symlink -> target-ours, chmod +x chmod.sh (same content), append to append.txt
        fs::remove_file(main_dir.join("link")).unwrap();
        symlink("target-ours", main_dir.join("link")).unwrap();
        fs::set_permissions(main_dir.join("chmod.sh"), fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(main_dir.join("append.txt"), "line1\nline2-added\n").unwrap();
        snap_msg(&repo, "main", "ours edits");

        // side: change symlink -> target-theirs, delete chmod.sh and append.txt
        fs::remove_file(side_dir.join("link")).unwrap();
        symlink("target-theirs", side_dir.join("link")).unwrap();
        fs::remove_file(side_dir.join("chmod.sh")).unwrap();
        fs::remove_file(side_dir.join("append.txt")).unwrap();
        let side_cs = snap_msg(&repo, "side", "theirs edits");

        let res = repo.merge("main", &side_cs[0].oid).unwrap();
        assert!(res.has_conflicts);
        assert!(res.conflicted_paths.contains(&"link".to_string()));
        assert!(res.conflicted_paths.contains(&"chmod.sh".to_string()));
        assert!(res.conflicted_paths.contains(&"append.txt".to_string()));
        assert_eq!(fs::read_link(main_dir.join("link")).unwrap(), Path::new("target-ours"));
        assert_eq!(fs::read_to_string(main_dir.join("chmod.sh")).unwrap(), "echo hello\n");
        let app = fs::read_to_string(main_dir.join("append.txt")).unwrap();
        assert!(app.contains("<<<<<<<") && app.contains("line2-added"), "append vs delete must keep markers + content: {app:?}");
    }

    #[test]
    fn sha256_git_visibility_layer_get_commit_returns_plaintext_message() {
        let home = tmp_home("sha256-git-layer-msg");
        let repo = Repo::init(&home, "app256").unwrap();
        repo.configure_git_hash_algo(layr_objects::GitHashAlgo::Sha256).unwrap();
        let main_dir = std::path::PathBuf::from(&repo.get_line("main").unwrap().unwrap().path);
        fs::write(main_dir.join("a.txt"), "root\n").unwrap();
        snap_msg(&repo, "main", "init");

        repo.create_git_layer("ext", vec!["ext/**".into()], None).unwrap();
        fs::create_dir_all(main_dir.join("ext")).unwrap();
        fs::write(main_dir.join("ext/x.txt"), "hello\n").unwrap();
        let cs = repo
            .commit(
                "main",
                CommitOptions { message: "ext sha256 plaintext".into(), layer: Some("ext".into()), ..Default::default() },
            )
            .unwrap();
        let ext_c = cs.iter().find(|c| c.layer == "ext").unwrap();
        let loaded = repo.get_commit(&ext_c.oid).unwrap().unwrap();
        assert!(loaded.message.contains("ext sha256 plaintext"), "got {:?}", loaded.message);
    }

    #[cfg(unix)]
    #[test]
    fn populate_line_rejects_symlink_traversal_dot_git_and_handles_stash_gitlink() {
        let home = tmp_home("ws-sym-dotgit-stash");
        let repo = Repo::init(&home, "app").unwrap();
        let outside = tmp_home("ws-outside-victim");
        let victim = outside.join("pwned.txt");
        fs::write(&victim, "original\n").unwrap();

        // 1. validate_workspace_rel_path rejects .git components (case-insensitive) and symlink ancestors.
        let main_line = repo.get_line("main").unwrap().unwrap();
        let ws = std::path::PathBuf::from(&main_line.path);
        assert!(Repo::validate_workspace_rel_path(&ws, ".git/config").is_err());
        assert!(Repo::validate_workspace_rel_path(&ws, "sub/.GIT/hooks/post-checkout").is_err());
        std::os::unix::fs::symlink(&outside, ws.join("a")).unwrap();
        let ff = FlatFile { bytes: b"overwritten\n".to_vec(), mode: 0o100644, symlink: false, mtime: 0 };
        assert!(repo.write_flat_file(&main_line, "a/pwned.txt", &ff).is_err(), "write_flat_file must not traverse symlink");
        assert_eq!(fs::read_to_string(&victim).unwrap(), "original\n");
        fs::remove_file(ws.join("a")).unwrap();

        // 2. stash_pop_with handles gitlink (0o160000) entries cleanly without corrupting workspace.
        fs::write(ws.join("keep.txt"), "base\n").unwrap();
        snap_msg(&repo, "main", "base");
        let base_oid = repo.get_ref("main", "refs/heads/main").unwrap().unwrap().target_oid;
        let base_c = repo.get_commit(&base_oid).unwrap().unwrap();
        let sub_oid = layr_objects::GitOid::from_hex("1111111111111111111111111111111111111111").unwrap();
        let mut entries = repo.read_git_tree_entries(&layr_objects::GitOid::from_hex(&base_c.tree_id).unwrap()).unwrap();
        entries.insert("submod".into(), crate::repo_merge::GitTreeLeaf::from_git_mode(0o160000, sub_oid));
        let stash_c = repo
            .create_main_commit_from_entries(
                &entries,
                vec![layr_objects::GitOid::from_hex(&base_oid).unwrap()],
                "stash with gitlink",
                "Test",
                "t@e.com",
                None,
                None,
                false,
            )
            .unwrap();
        repo.set_ref("main", "refs/stash/0", &stash_c.oid, false).unwrap();
        repo.stash_pop_with("main", Some("refs/stash/0"), false).unwrap();
        assert!(ws.join("submod").is_dir(), "gitlink entry must create directory on stash pop");
        assert_eq!(fs::read_to_string(ws.join("keep.txt")).unwrap(), "base\n");
    }
}
