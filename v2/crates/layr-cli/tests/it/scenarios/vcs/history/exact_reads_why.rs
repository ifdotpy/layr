use std::fs;
use crate::support::{assert_ok, run_layr, tmp_dir};

#[test]
fn cli_agentic_wave1_exact_reads_who_else_why_and_machine_lease() {
    let home = tmp_dir("agentic-wave1");
    assert_ok(&run_layr(&home, None, &["new", "w1"]), "layr new");
    let main_dir = home.join("projects/w1/lines/main");

    fs::write(main_dir.join("app.rs"), "fn one() {}\nfn two() {}\n").unwrap();
    assert_ok(&run_layr(&home, Some(&main_dir), &["snap", "-m", "initial app"]), "snap 1");
    let c1 = assert_ok(&run_layr(&home, Some(&main_dir), &["git", "rev-parse", "@"]), "rev-parse 1")
        .trim()
        .to_string();

    fs::write(main_dir.join("app.rs"), "fn one() {}\nfn two() {}\nfn three() {}\n").unwrap();
    assert_ok(&run_layr(&home, Some(&main_dir), &["snap", "-m", "add three"]), "snap 2");
    let c2 = assert_ok(&run_layr(&home, Some(&main_dir), &["git", "rev-parse", "@"]), "rev-parse 2")
        .trim()
        .to_string();

    // 1. Exact-state file read via `layr show <rev>:<path>` (raw and --json)
    let raw_c1 = assert_ok(
        &run_layr(&home, Some(&main_dir), &["git", "show", &format!("{c1}:app.rs")]),
        "show c1:app.rs",
    );
    assert_eq!(raw_c1, "fn one() {}\nfn two() {}\n");

    let json_c1 = assert_ok(
        &run_layr(&home, Some(&main_dir), &["--json", "git", "show", &format!("{c1}:app.rs")]),
        "show --json c1:app.rs",
    );
    let file_dto: layr_api::FileAtRev = serde_json::from_str(&json_c1).unwrap();
    assert_eq!(file_dto.oid, c1);
    assert_eq!(file_dto.content, "fn one() {}\nfn two() {}\n");

    // 2. Exact-state blame via `layr git blame --rev <c2> app.rs --json`
    let blame_json = assert_ok(
        &run_layr(&home, Some(&main_dir), &["--json", "git", "blame", "--rev", &c2, "app.rs"]),
        "blame --rev",
    );
    let blame_dto: layr_api::BlameAtRev = serde_json::from_str(&blame_json).unwrap();
    assert_eq!(blame_dto.rows.len(), 3);
    assert_eq!(blame_dto.rows[0].oid, c1);
    assert_eq!(blame_dto.rows[2].oid, c2);

    // 3. Pre-edit overlap awareness via `layr status app.rs --json` (folded into status, 0 new verbs)
    assert_ok(&run_layr(&home, Some(&main_dir), &["fork", "agent-b"]), "fork agent-b");
    let sib_dir = home.join("projects/w1/lines/agent-b");
    fs::write(sib_dir.join("app.rs"), "fn one() {}\nfn two() {}\nfn three_wip() {}\n").unwrap();
    let who_json = assert_ok(
        &run_layr(&home, Some(&main_dir), &["--json", "status", "app.rs"]),
        "status app.rs",
    );
    let who_dto: layr_api::WhoElseReport = serde_json::from_str(&who_json).unwrap();
    assert_eq!(who_dto.matches.len(), 1);
    assert_eq!(who_dto.matches[0].line, "agent-b");
    assert_eq!(who_dto.matches[0].source, layr_api::WhoElseSource::WorkingTree);

    // 3a. After agent-b SNAPS its change (unlanded), `status app.rs` must STILL see it (P0.1)!
    assert_ok(
        &run_layr(&home, Some(&sib_dir), &["snap", "-m", "wip three"]),
        "snap agent-b",
    );
    let who_after_snap = assert_ok(
        &run_layr(&home, Some(&main_dir), &["--json", "status", "app.rs"]),
        "status app.rs after snap",
    );
    let who_after_dto: layr_api::WhoElseReport = serde_json::from_str(&who_after_snap).unwrap();
    assert_eq!(who_after_dto.matches.len(), 1);
    assert_eq!(who_after_dto.matches[0].line, "agent-b");
    assert_eq!(who_after_dto.matches[0].source, layr_api::WhoElseSource::Unlanded);

    // 3b. Abandon agent-b with `--reason` and ensure `layr why` surfaces the rejected attempt
    let close_json = assert_ok(
        &run_layr(
            &home,
            Some(&main_dir),
            &["--json", "close", "agent-b", "--force", "--reason", "three_wip failed borrowck"],
        ),
        "close agent-b --reason",
    );
    let close_val: serde_json::Value = serde_json::from_str(&close_json).unwrap();
    assert_eq!(close_val["closed"], "agent-b");

    // 3c. Universal --json on `diff`, `git show @` (changed_files only), and `undo --op` CAS guard
    let show_commit_json = assert_ok(
        &run_layr(&home, Some(&main_dir), &["--json", "git", "show", "@"]),
        "git show @ --json",
    );
    let show_commit_val: serde_json::Value = serde_json::from_str(&show_commit_json).unwrap();
    assert_eq!(show_commit_val["changed_files"], serde_json::json!(["app.rs"]));

    let bad_undo = run_layr(&home, Some(&main_dir), &["--json", "undo", "--op", "op-nonexistent"]);
    assert!(!bad_undo.status.success(), "undo --op with wrong id must fail");
    let bad_undo_err: serde_json::Value = serde_json::from_str(
        &String::from_utf8_lossy(&bad_undo.stderr),
    )
    .expect("json error on stderr");
    assert_eq!(bad_undo_err["ok"], false);

    // 4. `layr --json run --exclusive` returns RunDigest + `layr why` has check evidence & rejected note
    assert_ok(
        &run_layr(&home, Some(&main_dir), &["sys", "config", "set", "check.smoke", "true"]),
        "config check.smoke",
    );
    let run_json = assert_ok(
        &run_layr(&home, Some(&main_dir), &["--json", "run", "--exclusive", "--check", "smoke"]),
        "run --exclusive --check smoke",
    );
    let run_digest: layr_api::RunDigest = serde_json::from_str(&run_json).unwrap();
    assert_eq!(run_digest.exit_code, 0);
    let why_json = assert_ok(
        &run_layr(&home, Some(&main_dir), &["--json", "why", "-L", "3,3", "app.rs"]),
        "why --json",
    );
    let why_dto: layr_api::WhyReport = serde_json::from_str(&why_json).unwrap();
    assert_eq!(why_dto.origins.len(), 1);
    assert_eq!(why_dto.origins[0].oid, c2);
    assert_eq!(why_dto.origins[0].checks.len(), 1);
    assert_eq!(why_dto.origins[0].checks[0].name, "smoke");
    assert_eq!(why_dto.origins[0].checks[0].exit_code, Some(0));
    let notes: Vec<_> = why_dto
        .origins
        .iter()
        .flat_map(|o| o.notes.iter())
        .chain(why_dto.path_notes.iter())
        .collect();
    assert!(
        notes.iter().any(|n| n.tag == "rejected" && n.body.contains("three_wip")),
        "expected rejected note from close --reason in why output: {why_dto:?}"
    );

    // A verified, unindexed Git parent is sufficient for both blame and evidence.
    let db = rusqlite::Connection::open(home.join("projects/w1/meta.sqlite")).unwrap();
    db.execute("DELETE FROM commits WHERE oid = ?1", [&c1]).unwrap();
    let why = assert_ok(&run_layr(&home, Some(&main_dir),
        &["--json", "why", "--rev", &c2, "-L", "1,3", "app.rs"]), "why across gap");
    let report: layr_api::WhyReport = serde_json::from_str(&why).unwrap();
    assert_eq!(report.attribution_mode, "first_parent");
    assert_eq!(report.origins[0].oid, c1);
    assert_eq!(report.origins[0].subject, "initial app");
    assert_eq!(report.origins[1].oid, c2);
    assert!(!db.query_row("SELECT EXISTS(SELECT 1 FROM commits WHERE oid = ?1)", [&c1],
        |r| r.get::<_, bool>(0)).unwrap());
    let _ = fs::remove_dir_all(&home);
}
