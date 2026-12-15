//! Property-based algebraic & `git merge-file` differential oracle for `merge_3way` and `merge_3way_union`.

use std::fs;
use std::path::PathBuf;
use std::process::Command;

use layr_core::{contains_conflict_markers, merge_3way, merge_3way_union};
use proptest::prelude::*;

struct CleanupDir(PathBuf);
impl Drop for CleanupDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

const EDIT_VOCAB: &[&str] = &["edit_a", "edit_b", "edit_c", "edit_d"];

fn lines_to_doc(lines: &[String]) -> Vec<u8> {
    if lines.is_empty() {
        Vec::new()
    } else {
        format!("{}\n", lines.join("\n")).into_bytes()
    }
}

#[derive(Clone, Debug)]
enum LineEdit {
    Keep,
    Insert { pos: usize, word: usize },
    Replace { pos: usize, word: usize },
    Delete { pos: usize },
}

fn line_edit_strategy() -> impl Strategy<Value = LineEdit> {
    prop_oneof![
        1 => Just(LineEdit::Keep),
        3 => (0usize..12, 0usize..EDIT_VOCAB.len())
            .prop_map(|(pos, word)| LineEdit::Insert { pos, word }),
        3 => (0usize..12, 0usize..EDIT_VOCAB.len())
            .prop_map(|(pos, word)| LineEdit::Replace { pos, word }),
        2 => (0usize..12).prop_map(|pos| LineEdit::Delete { pos }),
    ]
}

fn apply_edits(base: &[String], edits: &[LineEdit]) -> Vec<u8> {
    let mut lines: Vec<String> = base.to_vec();
    for edit in edits {
        match *edit {
            LineEdit::Keep => {}
            LineEdit::Insert { pos, word } => {
                let idx = pos % (lines.len() + 1);
                lines.insert(idx, EDIT_VOCAB[word].to_string());
            }
            LineEdit::Replace { pos, word } => {
                if !lines.is_empty() {
                    let idx = pos % lines.len();
                    lines[idx] = EDIT_VOCAB[word].to_string();
                }
            }
            LineEdit::Delete { pos } => {
                if !lines.is_empty() {
                    let idx = pos % lines.len();
                    lines.remove(idx);
                }
            }
        }
    }
    lines_to_doc(&lines)
}

/// Generates `(base, ours, theirs)` where `base` has distinct anchor lines (`base_0..base_n`)
/// and `ours`/`theirs` are structured edits of `base`. Distinct base anchors give a unique LCS
/// alignment (avoiding equal-cost Myers vs xdiff tie-breaks on repeated identical lines) while
/// still exercising frequent clean 3-way merges, identical edits, and real conflicts.
fn derived_merge_triple() -> impl Strategy<Value = (Vec<u8>, Vec<u8>, Vec<u8>)> {
    (
        2usize..=10,
        prop::collection::vec(line_edit_strategy(), 0..=2),
        prop::collection::vec(line_edit_strategy(), 0..=2),
    )
        .prop_map(|(n, ours_edits, theirs_edits)| {
            let base_lines: Vec<String> = (0..n).map(|i| format!("base_{i}")).collect();
            let base = lines_to_doc(&base_lines);
            let ours = apply_edits(&base_lines, &ours_edits);
            let theirs = apply_edits(&base_lines, &theirs_edits);
            (base, ours, theirs)
        })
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

/// Runs `git merge-file -p` in an isolated temp dir with RAII cleanup.
/// Panics on setup or fatal Git errors (never silently skips the oracle).
fn git_merge_file_oracle(base: &[u8], ours: &[u8], theirs: &[u8]) -> (bool, Vec<u8>) {
    let dir = std::env::temp_dir().join(format!(
        "layr-prop-merge-{}-{}",
        std::process::id(),
        uuid::Uuid::now_v7().simple()
    ));
    fs::create_dir_all(&dir).expect("create temp merge dir");
    let _guard = CleanupDir(dir.clone());
    let b = dir.join("base");
    let o = dir.join("ours");
    let t = dir.join("theirs");
    fs::write(&b, base).expect("write base");
    fs::write(&o, ours).expect("write ours");
    fs::write(&t, theirs).expect("write theirs");

    let out = isolated_git_cmd()
        .current_dir(&dir)
        .env("GIT_CEILING_DIRECTORIES", dir.parent().unwrap_or(&dir))
        .args(["merge-file", "-p"])
        .arg(&o)
        .arg(&b)
        .arg(&t)
        .output()
        .expect("spawn git merge-file");
    let code = out.status.code().expect("git merge-file exit code");
    assert!(
        code < 128,
        "git merge-file fatal error (code={code}): {}",
        String::from_utf8_lossy(&out.stderr)
    );
    (code > 0, out.stdout)
}

/// Documented intentional divergence from `git merge-file`:
/// `layr::merge_3way` treats a deletion of `[0..1)` and an append at `[1..1)` as disjoint hunks
/// (`"alpha\n"` clean), whereas `git merge-file` marks adjacent boundary delete+append as a conflict.
#[test]
fn documented_disjoint_delete_and_append_boundary_behavior() {
    let base = b"line_a\n";
    let ours = b"";
    let theirs = b"line_a\nalpha\n";
    let res = merge_3way(base, ours, theirs);
    assert!(!res.has_conflicts, "layr merge_3way resolves disjoint [0..1) delete + [1..1) append");
    assert_eq!(res.content, b"alpha\n");
    let (git_conflict, _) = git_merge_file_oracle(base, ours, theirs);
    assert!(git_conflict, "git merge-file treats adjacent boundary delete+append as conflict");
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    #[test]
    fn merge_3way_obeys_identity_symmetry_and_git_merge_file_agreement(
        (base, ours, theirs) in derived_merge_triple()
    ) {
        // 1. Algebraic identity laws.
        let id_ours = merge_3way(&base, &ours, &base);
        prop_assert!(!id_ours.has_conflicts);
        prop_assert_eq!(id_ours.content, ours.clone());

        let id_theirs = merge_3way(&base, &base, &theirs);
        prop_assert!(!id_theirs.has_conflicts);
        prop_assert_eq!(id_theirs.content, theirs.clone());

        let id_same = merge_3way(&base, &ours, &ours);
        prop_assert!(!id_same.has_conflicts);
        prop_assert_eq!(id_same.content, ours.clone());

        // 2. Conflict-detection symmetry: swapping ours/theirs never flips clean <-> conflict.
        let lr = merge_3way(&base, &ours, &theirs);
        let rl = merge_3way(&base, &theirs, &ours);
        prop_assert_eq!(lr.has_conflicts, rl.has_conflicts);

        // 3. Clean merge never contains conflict markers; union merge on arbitrary UTF-8 never emits markers.
        if !lr.has_conflicts {
            prop_assert!(!contains_conflict_markers(&lr.content));
        }
        if let Some((union_bytes, _)) = merge_3way_union(&base, &ours, &theirs) {
            prop_assert!(!contains_conflict_markers(&union_bytes));
        }

        // 4. Differential oracle against `git merge-file -p`:
        //    Whenever both `layr::merge_3way` and `git merge-file` produce a clean merge,
        //    the resulting bytes must agree identically.
        let (git_conflict, git_merged) = git_merge_file_oracle(&base, &ours, &theirs);
        if !lr.has_conflicts && !git_conflict {
            prop_assert_eq!(lr.content, git_merged);
        }
    }

    #[test]
    fn merge_3way_binary_never_panics_and_conflicts_on_divergent_changes(
        mut base in prop::collection::vec(any::<u8>(), 0..32),
        mut ours in prop::collection::vec(any::<u8>(), 0..32),
        mut theirs in prop::collection::vec(any::<u8>(), 0..32),
    ) {
        // Force invalid UTF-8 (`0xff`) so inputs are unambiguously binary for both `merge_3way`
        // and `merge_3way_union` (note: NUL `0x00` alone is valid UTF-8).
        base.push(0xff);
        ours.push(0xff);
        theirs.push(0xff);

        // 1. Explicit non-divergent binary triples: both `merge_3way` and `merge_3way_union`
        //    must resolve cleanly to the exact changed/identical bytes with 0 union regions.
        for (o, t, expected) in [
            (&ours, &base, &ours),
            (&base, &theirs, &theirs),
            (&ours, &ours, &ours),
        ] {
            let clean = merge_3way(&base, o, t);
            prop_assert!(!clean.has_conflicts, "non-divergent binary blobs must resolve cleanly");
            prop_assert_eq!(&clean.content, expected);
            let (u_bytes, u_regions) = merge_3way_union(&base, o, t)
                .expect("non-divergent binary blobs must resolve via merge_3way_union");
            prop_assert_eq!(u_regions, 0);
            prop_assert_eq!(&u_bytes, expected);
        }

        // 2. Divergent binary blobs must always conflict and be rejected by `merge_3way_union`.
        let res = merge_3way(&base, &ours, &theirs);
        if ours != theirs && ours != base && theirs != base {
            prop_assert!(res.has_conflicts, "divergent binary blobs must always conflict");
            prop_assert!(
                merge_3way_union(&base, &ours, &theirs).is_none(),
                "union merge must reject divergent binary blobs"
            );
        }
    }

    #[test]
    fn merge_3way_union_always_merges_guaranteed_append_insertions(
        prefix in prop::collection::vec("[a-z]{3,8}", 1..=4),
        ours_add in prop::collection::vec("ours_[a-z]{3,6}", 1..=3),
        theirs_add in prop::collection::vec("theirs_[a-z]{3,6}", 1..=3),
    ) {
        // Guaranteed non-vacuous union case: both sides append distinct lines to a shared base.
        let base_str = format!("{}\n", prefix.join("\n"));
        let ours_str = format!("{base_str}{}\n", ours_add.join("\n"));
        let theirs_str = format!("{base_str}{}\n", theirs_add.join("\n"));

        let (merged, regions) = merge_3way_union(
            base_str.as_bytes(),
            ours_str.as_bytes(),
            theirs_str.as_bytes(),
        )
        .expect("append-only union merge must succeed");
        prop_assert!(regions >= 1, "expected at least 1 union region, got {regions}");
        prop_assert!(!contains_conflict_markers(&merged));

        let expected = format!("{base_str}{}\n{}\n", ours_add.join("\n"), theirs_add.join("\n"));
        prop_assert_eq!(String::from_utf8(merged).unwrap(), expected);
    }
}
