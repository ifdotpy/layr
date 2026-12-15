//! Stateful 2-layer `Repo` property model (`main` + `private` + exact `undo` + private blob
//! non-leakage in `pool.git_objects_dir()` + mandatory isolated `git fsck --strict`).

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use layr_core::{CommitOptions, Repo};
use layr_objects::{GitObjKind, git_hash};
use proptest::prelude::*;

#[derive(Clone, Debug)]
enum RepoOp {
    WriteMain { file: u8, payload: u8 },
    DeleteMain { file: u8 },
    WritePrivate { file: u8, payload: u8 },
    DeletePrivate { file: u8 },
    Snap,
    Undo,
}

fn op_strategy() -> impl Strategy<Value = RepoOp> {
    prop_oneof![
        4 => (0u8..4, 0u8..20).prop_map(|(file, payload)| RepoOp::WriteMain { file, payload }),
        1 => (0u8..4).prop_map(|file| RepoOp::DeleteMain { file }),
        3 => (0u8..3, 0u8..20).prop_map(|(file, payload)| RepoOp::WritePrivate { file, payload }),
        1 => (0u8..3).prop_map(|file| RepoOp::DeletePrivate { file }),
        3 => Just(RepoOp::Snap),
        2 => Just(RepoOp::Undo),
    ]
}

fn read_workspace_files(root: &Path) -> BTreeMap<String, Vec<u8>> {
    fn walk(base: &Path, dir: &Path, out: &mut BTreeMap<String, Vec<u8>>) {
        let Ok(entries) = fs::read_dir(dir) else { return };
        for entry in entries.flatten() {
            let p = entry.path();
            let name = entry.file_name();
            if name == ".git" || name == ".layr" {
                continue;
            }
            let meta = fs::symlink_metadata(&p).unwrap();
            if meta.is_dir() {
                walk(base, &p, out);
            } else if meta.is_file() {
                let rel = p
                    .strip_prefix(base)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                out.insert(rel, fs::read(&p).unwrap());
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    out
}

struct CleanupDir(PathBuf);
impl Drop for CleanupDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn isolated_git_cmd() -> Command {
    let mut cmd = Command::new("git");
    for (k, _) in std::env::vars_os() {
        if k.to_str().is_some_and(|s| s.starts_with("GIT_")) {
            cmd.env_remove(&k);
        }
    }
    cmd.env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null");
    cmd
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(16))]

    #[test]
    fn two_layer_repo_preserves_zero_private_leak_undo_and_git_fsck(
        ops in prop::collection::vec(op_strategy(), 3..14)
    ) {
        let home = std::env::temp_dir().join(format!(
            "layr-model-repo-{}-{}",
            std::process::id(),
            uuid::Uuid::now_v7().simple()
        ));
        let _guard = CleanupDir(home.clone());

        let repo = Repo::init(&home, "model").unwrap();
        repo.create_private_layer("secrets", vec![".secret/*".to_string()])
            .unwrap();
        let main_dir = PathBuf::from(repo.get_line("main").unwrap().unwrap().path);

        // Seed an initial clean commit so `main` always has a head.
        fs::write(main_dir.join("seed.txt"), b"seed\n").unwrap();
        let seed_commits = repo
            .commit(
                "main",
                CommitOptions {
                    message: "seed".into(),
                    ..Default::default()
                },
            )
            .unwrap();
        prop_assert!(!seed_commits.is_empty());

        // Exact committed vs working state per layer (no sticky booleans!).
        // `read_workspace_files(&main_dir)` includes `seed.txt` and `layr.toml` created by `create_private_layer`.
        let mut main_committed: BTreeMap<String, Vec<u8>> = read_workspace_files(&main_dir);
        let mut main_working = main_committed.clone();
        let mut priv_committed: BTreeMap<String, Vec<u8>> = BTreeMap::new();
        let mut priv_working: BTreeMap<String, Vec<u8>> = BTreeMap::new();

        // Retain EVERY generated private payload (including overwritten ones) so we can verify
        // its canonical Git blob OID NEVER exists in `pool.git_objects_dir()`.
        let mut all_private_payloads: Vec<Vec<u8>> = Vec::new();

        // Exact undo stack of committed states: (layer_heads, main_committed, priv_committed).
        let init_heads = repo.get_line("main").unwrap().unwrap().layer_heads;
        let mut committed_stack: Vec<(
            BTreeMap<String, String>,
            BTreeMap<String, Vec<u8>>,
            BTreeMap<String, Vec<u8>>,
        )> = vec![(init_heads, main_committed.clone(), priv_committed.clone())];
        let mut undo_executed = 0usize;

        for (step, op) in ops.into_iter().enumerate() {
            match op {
                RepoOp::WriteMain { file, payload } => {
                    let name = format!("pub_{file}.txt");
                    let body = format!("public-{step}-{payload}\n").into_bytes();
                    fs::write(main_dir.join(&name), &body).unwrap();
                    main_working.insert(name, body);
                }
                RepoOp::DeleteMain { file } => {
                    let name = format!("pub_{file}.txt");
                    let p = main_dir.join(&name);
                    if p.exists() {
                        fs::remove_file(p).unwrap();
                    }
                    main_working.remove(&name);
                }
                RepoOp::WritePrivate { file, payload } => {
                    let rel = format!(".secret/key_{file}.env");
                    let body = format!("TOP_SECRET_TOKEN_{step}_{payload}_NEVER_LEAK\n").into_bytes();
                    let abs = main_dir.join(&rel);
                    fs::create_dir_all(abs.parent().unwrap()).unwrap();
                    fs::write(&abs, &body).unwrap();
                    all_private_payloads.push(body.clone());
                    priv_working.insert(rel, body);
                }
                RepoOp::DeletePrivate { file } => {
                    let rel = format!(".secret/key_{file}.env");
                    let p = main_dir.join(&rel);
                    if p.exists() {
                        fs::remove_file(p).unwrap();
                    }
                    priv_working.remove(&rel);
                }
                RepoOp::Snap => {
                    let main_dirty = main_working != main_committed;
                    let priv_dirty = priv_working != priv_committed;

                    // ADR-0003 invariant: when BOTH `main` and `secrets` have real diffs against
                    // their committed trees, an un-scoped commit MUST refuse to mix commit messages.
                    if main_dirty && priv_dirty {
                        let mixed_err = repo
                            .commit(
                                "main",
                                CommitOptions {
                                    message: format!("mixed-{step}"),
                                    ..Default::default()
                                },
                            )
                            .expect_err("ADR-0003 must refuse mixed-layer commit without --layer");
                        prop_assert!(
                            mixed_err.to_string().contains("refusing to mix"),
                            "unexpected error: {mixed_err:#}"
                        );
                    }

                    // Commit each dirty layer explicitly.
                    if main_dirty {
                        let commits = repo
                            .commit(
                                "main",
                                CommitOptions {
                                    message: format!("step-{step}-main"),
                                    layer: Some("main".into()),
                                    ..Default::default()
                                },
                            )
                            .unwrap();
                        prop_assert_eq!(commits.len(), 1);
                        prop_assert_eq!(commits[0].layer.as_str(), "main");
                        let files = repo.read_commit_files(&commits[0]).unwrap();
                        for rel in files.keys() {
                            prop_assert!(
                                !rel.starts_with(".secret/"),
                                "LEAK: private path '{rel}' appeared in main commit {}",
                                commits[0].oid
                            );
                        }
                        main_committed = main_working.clone();
                        let heads = repo.get_line("main").unwrap().unwrap().layer_heads;
                        committed_stack.push((heads, main_committed.clone(), priv_committed.clone()));
                    }
                    if priv_dirty {
                        let commits = repo
                            .commit(
                                "main",
                                CommitOptions {
                                    message: format!("step-{step}-secrets"),
                                    layer: Some("secrets".into()),
                                    ..Default::default()
                                },
                            )
                            .unwrap();
                        prop_assert_eq!(commits.len(), 1);
                        prop_assert_eq!(commits[0].layer.as_str(), "secrets");
                        priv_committed = priv_working.clone();
                        let heads = repo.get_line("main").unwrap().unwrap().layer_heads;
                        committed_stack.push((heads, main_committed.clone(), priv_committed.clone()));
                    }
                }
                RepoOp::Undo => {
                    let clean = main_working == main_committed && priv_working == priv_committed;
                    if clean && committed_stack.len() > 1 {
                        // Pop current committed state; undo MUST succeed and restore exact prior
                        // head map AND complete workspace file set (zero stale files).
                        committed_stack.pop();
                        let (expected_heads, exp_main, exp_priv) = committed_stack.last().unwrap().clone();
                        repo.undo().expect("undo of clean committed state must succeed");
                        undo_executed += 1;
                        let actual_heads = repo.get_line("main").unwrap().unwrap().layer_heads;
                        prop_assert_eq!(
                            actual_heads,
                            expected_heads,
                            "undo did not restore exact prior layer_heads map"
                        );
                        main_committed = exp_main;
                        priv_committed = exp_priv;
                        let mut expected_disk = main_committed.clone();
                        expected_disk.extend(priv_committed.clone());
                        let actual_disk = read_workspace_files(&main_dir);
                        prop_assert_eq!(
                            actual_disk,
                            expected_disk,
                            "undo left stale or mismatched files on disk"
                        );
                        main_working = main_committed.clone();
                        priv_working = priv_committed.clone();
                    }
                }
            }
        }

        // Guarantee EVERY proptest case executes at least one real `Repo::undo()` with full
        // head-map and complete workspace file-set verification (never vacuous regardless of RNG seed).
        if undo_executed == 0 {
            // Flush any pending working edits cleanly so workspace is clean before the guaranteed commit+undo pair.
            if main_working != main_committed {
                repo.commit(
                    "main",
                    CommitOptions {
                        message: "flush-main".into(),
                        layer: Some("main".into()),
                        ..Default::default()
                    },
                )
                .unwrap();
                main_committed = main_working.clone();
                let heads = repo.get_line("main").unwrap().unwrap().layer_heads;
                committed_stack.push((heads, main_committed.clone(), priv_committed.clone()));
            }
            if priv_working != priv_committed {
                repo.commit(
                    "main",
                    CommitOptions {
                        message: "flush-secrets".into(),
                        layer: Some("secrets".into()),
                        ..Default::default()
                    },
                )
                .unwrap();
                priv_committed = priv_working.clone();
                let heads = repo.get_line("main").unwrap().unwrap().layer_heads;
                committed_stack.push((heads, main_committed.clone(), priv_committed.clone()));
            }
            // Write and commit a temporary sentinel file, then undo it and verify it disappears from disk.
            fs::write(main_dir.join("undo_sentinel.txt"), b"undo-check\n").unwrap();
            repo.commit(
                "main",
                CommitOptions {
                    message: "undo-sentinel".into(),
                    layer: Some("main".into()),
                    ..Default::default()
                },
            )
            .unwrap();
            let (expected_heads, exp_main, exp_priv) = committed_stack.last().unwrap().clone();
            repo.undo().expect("guaranteed undo of sentinel commit must succeed");
            undo_executed += 1;
            let actual_heads = repo.get_line("main").unwrap().unwrap().layer_heads;
            prop_assert_eq!(actual_heads, expected_heads, "guaranteed undo head mismatch");
            let mut expected_disk = exp_main;
            expected_disk.extend(exp_priv);
            prop_assert_eq!(
                read_workspace_files(&main_dir),
                expected_disk,
                "guaranteed undo left stale sentinel or mismatched files on disk"
            );
        }
        prop_assert!(undo_executed >= 1);

        // 1. Zero-leak object-store check:
        //    (a) NO generated private payload (even overwritten/deleted) may exist as a Git blob OID.
        for payload in &all_private_payloads {
            let git_oid = git_hash(GitObjKind::Blob, payload);
            prop_assert!(
                !repo.pool.has_git(&git_oid),
                "LEAK: private blob {} exists in public pool.git_objects_dir()!",
                git_oid.to_hex()
            );
            let hex = git_oid.to_hex();
            let loose_path = repo.pool.git_objects_dir().join(&hex[..2]).join(&hex[2..]);
            prop_assert!(
                !loose_path.exists(),
                "LEAK: private loose Git object found on disk at {}",
                loose_path.display()
            );
        }
        //    (b) Scan EVERY object in the public Git object pool (`cat-file --batch-all-objects --batch`)
        //        for private payload markers or `.secret/` filenames (catches transformed/packed leaks too).
        let dot_git = main_dir.join(".git");
        prop_assert!(dot_git.exists(), "expected .git metadata in main line {}", main_dir.display());
        let cat_all = isolated_git_cmd()
            .current_dir(&main_dir)
            .env("GIT_OBJECT_DIRECTORY", repo.pool.git_objects_dir())
            .args(["cat-file", "--batch-all-objects", "--batch"])
            .output()
            .expect("spawn git cat-file --batch-all-objects");
        prop_assert!(
            cat_all.status.success(),
            "git cat-file --batch-all-objects failed: {}",
            String::from_utf8_lossy(&cat_all.stderr)
        );
        let raw_pool = String::from_utf8_lossy(&cat_all.stdout);
        prop_assert!(
            !raw_pool.contains("TOP_SECRET_TOKEN_"),
            "LEAK: private payload marker found inside public Git object pool!"
        );
        prop_assert!(
            !raw_pool.contains("key_0.env")
                && !raw_pool.contains("key_1.env")
                && !raw_pool.contains("key_2.env"),
            "LEAK: private filename found inside public Git object pool!"
        );
        prop_assert!(
            !raw_pool.contains("-secrets") && !raw_pool.contains("flush-secrets"),
            "LEAK: private-layer commit message found inside public Git object pool!"
        );

        // 2. Final main commit tree contains zero private paths.
        let final_line = repo.get_line("main").unwrap().unwrap();
        let main_oid = final_line.layer_heads.get("main").expect("main layer head");
        let commit = repo.get_commit(main_oid).unwrap().expect("main commit record");
        let files = repo.read_commit_files(&commit).unwrap();
        for rel in files.keys() {
            prop_assert!(
                !rel.starts_with(".secret/"),
                "LEAK: final main commit {} contains private file '{rel}'",
                main_oid
            );
        }

        // 3. Mandatory isolated `git fsck --strict` oracle (must never silently skip).
        let fsck = isolated_git_cmd()
            .current_dir(&main_dir)
            .args(["fsck", "--strict"])
            .output()
            .expect("spawn git fsck");
        prop_assert!(
            fsck.status.success(),
            "git fsck --strict failed:\nstdout={}\nstderr={}",
            String::from_utf8_lossy(&fsck.stdout),
            String::from_utf8_lossy(&fsck.stderr)
        );
    }
}
