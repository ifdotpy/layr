//! Stateful 2-layer `Repo` property model (`main` + `private` + exact `undo` + private blob
//! non-leakage in `pool.git_objects_dir()` + mandatory isolated `git fsck --strict`).

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use layr_core::{CommitOptions, FileChangeKind, Repo};
use layr_objects::{GitObjKind, git_hash};
use proptest::prelude::*;

use crate::{CleanupDir, isolated_git_cmd};

type Files = BTreeMap<String, Vec<u8>>;

fn expected_layer_status(working: &Files, committed: &Files) -> BTreeMap<String, FileChangeKind> {
    let mut out = BTreeMap::new();
    for k in working.keys().chain(committed.keys()) {
        match (committed.get(k), working.get(k)) {
            (None, Some(_)) => {
                out.insert(k.clone(), FileChangeKind::Added);
            }
            (Some(_), None) => {
                out.insert(k.clone(), FileChangeKind::Deleted);
            }
            (Some(a), Some(b)) if a != b => {
                out.insert(k.clone(), FileChangeKind::Modified);
            }
            _ => {}
        }
    }
    out
}

fn assert_status_matches_oracle(
    repo: &Repo,
    main_working: &Files,
    main_committed: &Files,
    priv_working: &Files,
    priv_committed: &Files,
    label: &str,
) -> Result<(), TestCaseError> {
    let st = repo.status("main").unwrap();
    let got_main: BTreeMap<String, FileChangeKind> = st
        .changes_by_layer
        .get("main")
        .map(|v| v.iter().map(|c| (c.path.clone(), c.kind.clone())).collect())
        .unwrap_or_default();
    let got_priv: BTreeMap<String, FileChangeKind> = st
        .changes_by_layer
        .get("secrets")
        .map(|v| v.iter().map(|c| (c.path.clone(), c.kind.clone())).collect())
        .unwrap_or_default();
    prop_assert_eq!(
        got_main,
        expected_layer_status(main_working, main_committed),
        "{} main status (paths + kinds) mismatch",
        label
    );
    prop_assert_eq!(
        got_priv,
        expected_layer_status(priv_working, priv_committed),
        "{} secrets status (paths + kinds) mismatch",
        label
    );
    Ok(())
}

#[derive(Clone)]
struct CommittedState {
    heads: BTreeMap<String, String>,
    main: Files,
    priv_: Files,
}

fn commit_dirty_layer(
    repo: &Repo,
    layer: &str,
    msg: String,
    main_committed: &mut Files,
    priv_committed: &mut Files,
    working: &Files,
    stack: &mut Vec<CommittedState>,
) {
    let commits = repo
        .commit(
            "main",
            CommitOptions { message: msg, layer: Some(layer.into()), ..Default::default() },
        )
        .unwrap();
    assert_eq!(commits.len(), 1);
    assert_eq!(commits[0].layer.as_str(), layer);
    if layer == "main" {
        let files = repo.read_commit_files(&commits[0]).unwrap();
        for rel in files.keys() {
            assert!(
                !rel.starts_with(".secret/"),
                "LEAK: private path '{rel}' appeared in main commit {}",
                commits[0].oid
            );
        }
        *main_committed = working.clone();
    } else {
        *priv_committed = working.clone();
    }
    let heads = repo.get_line("main").unwrap().unwrap().layer_heads;
    stack.push(CommittedState {
        heads,
        main: main_committed.clone(),
        priv_: priv_committed.clone(),
    });
}

fn assert_restored_state(repo: &Repo, main_dir: &Path, expected: &CommittedState, ctx: &str) {
    let actual_heads = repo.get_line("main").unwrap().unwrap().layer_heads;
    assert_eq!(actual_heads, expected.heads, "{ctx}: layer_heads mismatch");
    let mut expected_disk = expected.main.clone();
    expected_disk.extend(expected.priv_.clone());
    assert_eq!(read_workspace_files(main_dir), expected_disk, "{ctx}: workspace files mismatch");
}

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
        let mut committed_stack = vec![CommittedState {
            heads: init_heads,
            main: main_committed.clone(),
            priv_: priv_committed.clone(),
        }];
        let mut undo_executed = 0usize;

        assert_status_matches_oracle(&repo, &main_working, &main_committed, &priv_working, &priv_committed, "initial")?;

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
                        commit_dirty_layer(
                            &repo,
                            "main",
                            format!("step-{step}-main"),
                            &mut main_committed,
                            &mut priv_committed,
                            &main_working,
                            &mut committed_stack,
                        );
                    }
                    if priv_dirty {
                        commit_dirty_layer(
                            &repo,
                            "secrets",
                            format!("step-{step}-secrets"),
                            &mut main_committed,
                            &mut priv_committed,
                            &priv_working,
                            &mut committed_stack,
                        );
                    }
                }
                RepoOp::Undo => {
                    let clean = main_working == main_committed && priv_working == priv_committed;
                    if clean && committed_stack.len() > 1 {
                        committed_stack.pop();
                        let expected = committed_stack.last().unwrap().clone();
                        repo.undo().expect("undo of clean committed state must succeed");
                        undo_executed += 1;
                        assert_restored_state(&repo, &main_dir, &expected, "random undo");
                        main_committed = expected.main;
                        priv_committed = expected.priv_;
                        main_working = main_committed.clone();
                        priv_working = priv_committed.clone();
                    }
                }
            }
            assert_status_matches_oracle(
                &repo,
                &main_working,
                &main_committed,
                &priv_working,
                &priv_committed,
                &format!("after step {step}"),
            )?;
        }

        // Guarantee EVERY proptest case executes at least one real `Repo::undo()` with full
        // head-map and complete workspace file-set verification (never vacuous regardless of RNG seed).
        if undo_executed == 0 {
            if main_working != main_committed {
                commit_dirty_layer(
                    &repo,
                    "main",
                    "flush-main".into(),
                    &mut main_committed,
                    &mut priv_committed,
                    &main_working,
                    &mut committed_stack,
                );
            }
            if priv_working != priv_committed {
                commit_dirty_layer(
                    &repo,
                    "secrets",
                    "flush-secrets".into(),
                    &mut main_committed,
                    &mut priv_committed,
                    &priv_working,
                    &mut committed_stack,
                );
            }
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
            let expected = committed_stack.last().unwrap().clone();
            repo.undo().expect("guaranteed undo of sentinel commit must succeed");
            undo_executed += 1;
            assert_restored_state(&repo, &main_dir, &expected, "guaranteed undo");
            main_committed = expected.main;
            priv_committed = expected.priv_;
            main_working = main_committed.clone();
            priv_working = priv_committed.clone();
            assert_status_matches_oracle(
                &repo,
                &main_working,
                &main_committed,
                &priv_working,
                &priv_committed,
                "after guaranteed undo",
            )?;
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
