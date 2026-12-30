use std::fs;

use crate::support::RepoFixture;

const NOT_CHECKED: &str = "Overlaps not checked (folder missing, unmounted or unreadable)";

/// `siblings` lines and `viewer` each hold an unsaved edit of every file in `files`.
fn overlapping(label: &str, siblings: &[&str], files: &[&str]) -> RepoFixture {
    let fx = RepoFixture::init(label, "app");
    for file in files {
        fs::write(fx.main.join(file), "base\n").unwrap();
    }
    fx.layr(&fx.main, ["snap", "-m", "seed"]).ok().unwrap();
    for name in siblings.iter().chain(&["viewer"]) {
        fx.layr(&fx.main, ["fork", name]).ok().unwrap();
        for file in files {
            fs::write(fx.line(name).join(file), format!("{name}\n")).unwrap();
        }
    }
    fx
}

fn status(fx: &RepoFixture, args: &[&str]) -> String {
    fx.layr(&fx.line("viewer"), ["status"].iter().chain(args).copied()).ok().unwrap().stdout
}

/// Files that overlap the same lines share one row with at most three names on each side; `--all-overlaps` prints every name and `--json` keeps every path. Two files or three lines print in full.
#[test]
fn human_radar_groups_files_and_shortens_long_lists() {
    let fx = overlapping("radar-many", &["s1", "s2", "s3", "s4", "s5"], &["a.txt", "b.txt", "c.txt", "d.txt"]);
    let short = status(&fx, &[]);
    assert!(short.contains("  ~ a.txt, b.txt, c.txt, +1 more  also dirty in: s1, s2, s3, +2 more\n"), "{short}");
    assert!(short.matches("also dirty in").count() == 1 && short.contains("names shortened"), "{short}");
    let full = status(&fx, &["--all-overlaps"]);
    assert!(
        full.contains("  ~ a.txt, b.txt, c.txt, d.txt  also dirty in: s1, s2, s3, s4, s5\n") && !full.contains("shortened"),
        "{full}"
    );
    let json: serde_json::Value = serde_json::from_str(&status(&fx, &["--json"])).unwrap();
    for file in ["a.txt", "b.txt", "c.txt", "d.txt"] {
        assert_eq!(json["overlaps"][file], serde_json::json!(["s1", "s2", "s3", "s4", "s5"]), "{json}");
    }

    // A file with other siblings gets its own row, and saved work is a separate relation.
    fx.layr(&fx.line("s1"), ["snap", "-m", "save s1"]).ok().unwrap();
    let mixed = status(&fx, &["--all-overlaps"]);
    assert!(mixed.contains("d.txt  also dirty in: s2, s3, s4, s5\n") && mixed.contains("d.txt  unlanded in: s1\n"), "{mixed}");

    let fx = overlapping("radar-few", &["s1", "s2", "s3"], &["a.txt", "b.txt"]);
    let few = status(&fx, &[]);
    for file in ["a.txt", "b.txt"] {
        assert!(few.contains(&format!("  ~ {file}  also dirty in: s1, s2, s3\n")), "{few}");
    }
    assert!(!few.contains("shortened"), "{few}");
}

/// A sibling whose folder is missing is named as not checked, in `status` and `status <path>`. A lazy clone has no files yet, so it is not.
#[test]
fn missing_folder_is_not_checked_and_a_lazy_line_is_skipped() {
    let fx = overlapping("radar-coverage", &["gone", "lazy"], &["a.txt"]);
    for name in ["gone", "lazy"] {
        fs::remove_dir_all(fx.line(name)).unwrap();
    }
    rusqlite::Connection::open(fx.sb.home().join("projects/app/meta.sqlite"))
        .unwrap()
        .execute("UPDATE lines SET mount_kind = 'lazy' WHERE name = 'lazy'", [])
        .unwrap();
    for args in [&[][..], &["a.txt"]] {
        let human = status(&fx, args);
        assert!(human.contains(&format!("{NOT_CHECKED}: gone")) && !human.contains("lazy"), "{args:?}: {human}");
        let json: serde_json::Value = serde_json::from_str(&status(&fx, &[args, &["--json"]].concat())).unwrap();
        assert_eq!(json["uncovered_lines"], serde_json::json!(["gone"]), "{args:?}: {json}");
    }
}

/// `status` names three lines that it could not check and points to `--all-overlaps` for the rest, also without any overlap row.
#[test]
fn many_unchecked_lines_point_to_all_overlaps() {
    let gone = ["g1", "g2", "g3", "g4", "g5", "g6"];
    let fx = overlapping("radar-gone", &gone, &["a.txt"]);
    for name in gone {
        fs::remove_dir_all(fx.line(name)).unwrap();
    }
    let short = status(&fx, &[]);
    assert!(short.contains(&format!("{NOT_CHECKED}: g1, g2, g3, +3 more\n")) && short.contains("pass --all-overlaps"), "{short}");
    assert!(!short.contains("Overlap radar"), "{short}");
    let full = status(&fx, &["--all-overlaps"]);
    assert!(full.contains(&format!("{NOT_CHECKED}: {}\n", gone.join(", "))) && !full.contains("shortened"), "{full}");
}

/// Twenty siblings, half with saved work: every line has exactly one relation, in the order of `--json`.
#[test]
fn many_siblings_split_into_dirty_and_unlanded() {
    let names: Vec<String> = (1..=20).map(|i| format!("s{i:02}")).collect();
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    let fx = overlapping("radar-twenty", &names, &["a.txt", "b.txt"]);
    let (saved, dirty) = names.split_at(10);
    for name in saved {
        fx.layr(&fx.line(name), ["snap", "-m", "save"]).ok().unwrap();
    }
    let full = status(&fx, &["--all-overlaps"]);
    for file in ["a.txt", "b.txt"] {
        for (relation, lines) in [("also dirty in", dirty), ("unlanded in", saved)] {
            assert!(full.contains(&format!("  ~ {file}  {relation}: {}\n", lines.join(", "))), "{file} {relation}: {full}");
        }
    }
    assert_eq!(full.matches("  ~ ").count(), 4, "{full}");
}
