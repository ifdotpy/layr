use std::fs;
use std::path::Path;
use crate::support::{assert_ok, run_layr, tmp_dir};

#[test]
fn union_merge_attribute_resolves_appends_and_reports_them() {
    let home = tmp_dir("union");
    assert_ok(&run_layr(&home, None, &["init", "app"]), "init");
    let main_dir = home.join("projects/app/lines/main");
    fs::create_dir_all(main_dir.join("docs")).unwrap();
    fs::write(main_dir.join(".gitattributes"), "docs/decision-log.md merge=union\n").unwrap();
    fs::write(main_dir.join("docs/decision-log.md"), "# Log\n\n## D001\nfirst\n").unwrap();
    fs::write(main_dir.join("notes.md"), "base\n").unwrap();
    assert_ok(&run_layr(&home, Some(&main_dir), &["snap", "-m", "init"]), "init snap");
    let new_line = |name: &str| {
        assert_ok(&run_layr(&home, Some(&main_dir), &["line", "new", name, "--from", "main"]), "line new");
        home.join("projects/app/lines").join(name)
    };
    let append = |dir: &Path, entry: &str, msg: &str| {
        let log = dir.join("docs/decision-log.md");
        let text = fs::read_to_string(&log).unwrap();
        fs::write(&log, format!("{text}\n{entry}\n")).unwrap();
        assert_ok(&run_layr(&home, Some(dir), &["snap", "-m", msg]), msg);
    };
    let (a, b, c) = (new_line("a"), new_line("b"), new_line("c"));
    append(&main_dir, "## D002\nmain entry", "main: D002");
    append(&a, "## D003\nline a entry", "a: D003");
    append(&b, "## D004\nline b entry", "b: D004");
    append(&c, "## D005\nline c entry", "c: D005");

    // Rebase: no conflict, both entries kept, target first, and the merge is reported.
    // The project stops on conflicts, and a union-merged file is not a conflict.
    fs::write(home.join("projects/app/layr.toml"), "[rebase]\nstop_on_conflicts = true\n").unwrap();
    let out = assert_ok(&run_layr(&home, Some(&a), &["git", "rebase", "main"]), "rebase a");
    assert!(out.contains("union-merged: docs/decision-log.md (1 region)") && out.contains("Rebased cleanly"), "{out}");
    let log = fs::read_to_string(a.join("docs/decision-log.md")).unwrap();
    assert_eq!(log, "# Log\n\n## D001\nfirst\n\n## D002\nmain entry\n\n## D003\nline a entry\n");

    // The JSON result carries the same list.
    let json = assert_ok(&run_layr(&home, Some(&b), &["--json", "git", "rebase", "main"]), "rebase b --json");
    let v: serde_json::Value = serde_json::from_str(json.trim()).unwrap();
    assert_eq!(v["union_merged"], serde_json::json!([{ "path": "docs/decision-log.md", "regions": 1 }]), "{json}");

    // land --rebase lands with both entries and reports the union.
    let out = assert_ok(&run_layr(&home, Some(&c), &["land", "--rebase"]), "land --rebase");
    assert!(out.contains("union-merged: docs/decision-log.md (1 region)"), "{out}");
    let landed = fs::read_to_string(main_dir.join("docs/decision-log.md")).unwrap();
    assert!(landed.ends_with("## D002\nmain entry\n\n## D005\nline c entry\n"), "{landed}");

    // The merge queue rebases b onto the new main and reports the union, in text and JSON.
    let b_head = assert_ok(&run_layr(&home, Some(&b), &["rev-parse", "@"]), "b head").trim().to_string();
    assert_ok(&run_layr(&home, Some(&main_dir), &["merge", &b_head, "--queue", "--title", "b"]), "queue b");
    let out = assert_ok(&run_layr(&home, Some(&main_dir), &["queue", "run"]), "queue run");
    assert!(out.contains("MERGED") && out.contains("union-merged: docs/decision-log.md (1 region)"), "{out}");
    let e_head = {
        let e = new_line("e");
        fs::write(e.join("docs/decision-log.md"), format!("{}\n## D006\ne entry\n", fs::read_to_string(e.join("docs/decision-log.md")).unwrap())).unwrap();
        assert_ok(&run_layr(&home, Some(&e), &["snap", "-m", "e: D006"]), "e snap");
        append(&main_dir, "## D007\nmain entry 2", "main: D007");
        assert_ok(&run_layr(&home, Some(&e), &["rev-parse", "@"]), "e head").trim().to_string()
    };
    assert_ok(&run_layr(&home, Some(&main_dir), &["merge", &e_head, "--queue", "--title", "e"]), "queue e");
    let json = assert_ok(&run_layr(&home, Some(&main_dir), &["--json", "queue", "run"]), "queue run --json");
    let v: serde_json::Value = serde_json::from_str(json.trim()).unwrap();
    assert_eq!(v[0]["union_merged"], serde_json::json!([{ "path": "docs/decision-log.md", "regions": 1 }]), "{json}");

    // Rewrites of the same existing lines still conflict, and a path without the
    // attribute merges exactly as before.
    fs::remove_file(home.join("projects/app/layr.toml")).unwrap();
    let d = new_line("d");
    for (dir, text) in [(&main_dir, "main rewrite\n"), (&d, "d rewrite\n")] {
        let log = fs::read_to_string(dir.join("docs/decision-log.md")).unwrap();
        fs::write(dir.join("docs/decision-log.md"), log.replace("first\n", text)).unwrap();
        fs::write(dir.join("notes.md"), text).unwrap();
        assert_ok(&run_layr(&home, Some(dir), &["snap", "-m", "rewrite"]), "rewrite");
    }
    let out = assert_ok(&run_layr(&home, Some(&d), &["git", "rebase", "main"]), "rebase d");
    assert!(out.contains("with conflicts in: docs/decision-log.md, notes.md") && !out.contains("union-merged"), "{out}");
    let notes = fs::read(d.join("notes.md")).unwrap();
    assert_eq!(notes, layr_core::merge_3way(b"base\n", b"main rewrite\n", b"d rewrite\n").content);
    let _ = fs::remove_dir_all(&home);
}
