use std::fs;

use layr_testkit::{assert_cost, fixtures};

use crate::support::RepoFixture;

const STALE_SIBLINGS: usize = 8;

/// `status` decides that overlapping siblings are inactive >7d from their recorded write activity, so it stats only the own line's files however many stale siblings overlap; a sibling with no record stays visible.
#[test]
fn stale_sibling_overlaps_cost_only_the_own_line_scan() {
    let fx = RepoFixture::init("stale-sibling-cost", "app");
    fixtures::seed_synthetic_rs_tree(&fx.main, 100).unwrap();
    fs::write(fx.main.join("README.md"), "base\n").unwrap();
    fx.layr(&fx.main, ["snap", "-m", "seed"]).ok().unwrap();

    let siblings: Vec<String> = (0..STALE_SIBLINGS).map(|i| format!("s{i:02}")).chain(["unknown".into()]).collect();
    for name in &siblings {
        fx.layr(&fx.main, ["fork", name]).ok().unwrap();
        fs::write(fx.line(name).join("README.md"), format!("{name}\n")).unwrap();
        fx.layr(&fx.line(name), ["snap", "-m", "sibling edit"]).ok().unwrap();
    }
    fx.layr(&fx.main, ["fork", "viewer"]).ok().unwrap();
    fs::write(fx.line("viewer").join("README.md"), "viewer\n").unwrap();

    let old_ts = layr_core::now_unix() - 14 * 86_400;
    let conn = rusqlite::Connection::open(fx.sb.home().join("projects/app/meta.sqlite")).unwrap();
    conn.execute("UPDATE lines SET created_at = ?1 WHERE name <> 'main' AND name <> 'viewer'", [old_ts]).unwrap();
    conn.execute("UPDATE lines SET write_activity_at = NULL WHERE name = 'unknown'", []).unwrap();
    conn.execute("UPDATE commits SET timestamp = ?1 WHERE message_blob = CAST('sibling edit' AS BLOB)", [old_ts]).unwrap();
    drop(conn);

    let viewer = fx.line("viewer");
    let (_, own) = fx.layr(&viewer, ["--json", "status", "--all-overlaps"]).measure().unwrap();
    let (out, cost) = fx.layr(&viewer, ["--json", "status"]).measure().unwrap();
    // `--all-overlaps` never checks sibling activity, so its stat count is the own line's scan alone.
    assert_cost!(own, { FilesStat >= 101 });
    let own_stat = own.0.get(&layr_testkit::Cost::FilesStat).copied().unwrap_or_default();
    assert_cost!(cost, { FilesStat == own_stat });
    let status: serde_json::Value = serde_json::from_str(&out.stdout).unwrap();
    let stale: Vec<String> = siblings[..STALE_SIBLINGS].to_vec();
    assert_eq!(status["stale_overlap_lines"], serde_json::json!(stale));
    assert_eq!(status["overlaps"]["README.md"], serde_json::json!(["unknown"]), "no recorded activity must stay visible");
}

/// Lines from before the activity record show as overlaps with a `layr sys sweep` hint; after the sweep records them (`--dry-run` and `cache sweep` record nothing, an unreadable line stays unrecorded), the stale siblings fold as before the upgrade.
#[test]
fn sys_sweep_backfills_activity_so_stale_siblings_fold_again() {
    let fx = RepoFixture::init("stale-sibling-backfill", "app");
    fs::write(fx.main.join("README.md"), "base\n").unwrap();
    fs::create_dir_all(fx.main.join("pkg")).unwrap();
    fs::write(fx.main.join("pkg/a.txt"), "a\n").unwrap();
    fx.layr(&fx.main, ["snap", "-m", "seed"]).ok().unwrap();
    let siblings: Vec<String> = (0..4).map(|i| format!("s{i}")).collect();
    for name in &siblings {
        fx.layr(&fx.main, ["fork", name]).ok().unwrap();
        fs::write(fx.line(name).join("README.md"), format!("{name}\n")).unwrap();
        fx.layr(&fx.line(name), ["snap", "-m", "sibling edit"]).ok().unwrap();
    }
    fx.layr(&fx.main, ["fork", "viewer"]).ok().unwrap();
    let viewer = fx.line("viewer");
    fs::write(viewer.join("README.md"), "viewer\n").unwrap();

    let db = fx.sb.home().join("projects/app/meta.sqlite");
    let sql = |q: &str| {
        rusqlite::Connection::open(&db).unwrap().execute(q, [layr_core::now_unix() - 14 * 86_400]).unwrap();
    };
    sql("UPDATE commits SET timestamp = ?1 WHERE message_blob = CAST('sibling edit' AS BLOB)");
    sql("UPDATE lines SET created_at = ?1 WHERE name LIKE 's%'");
    let status =
        || serde_json::from_str::<serde_json::Value>(&fx.layr(&viewer, ["--json", "status"]).ok().unwrap().stdout).unwrap();
    let folded = status();
    assert_eq!(folded["stale_overlap_lines"], serde_json::json!(siblings));

    // An upgraded project: the lines have no record yet. They stay visible, with a hint.
    sql("UPDATE lines SET write_activity_at = NULL WHERE name LIKE 's%' AND ?1 IS NOT NULL");
    let upgraded = status();
    assert_eq!(upgraded["overlaps"]["README.md"], serde_json::json!(siblings));
    assert_eq!(upgraded["unrecorded_overlap_lines"], serde_json::json!(siblings));
    assert!(upgraded.get("stale_overlap_lines").is_none(), "{upgraded}");
    let human = fx.layr(&viewer, ["status"]).ok().unwrap().stdout;
    assert!(human.contains("4 with no recorded activity") && human.contains("layr sys sweep"), "{human}");

    let dry: serde_json::Value =
        serde_json::from_str(&fx.layr(&viewer, ["--json", "sys", "sweep", "--dry-run"]).ok().unwrap().stdout).unwrap();
    assert_eq!(dry["line_activity"]["lines"], serde_json::json!(siblings));
    assert_eq!(dry["line_activity"]["recorded"], serde_json::json!([]));
    assert_eq!(status()["unrecorded_overlap_lines"], serde_json::json!(siblings), "--dry-run records nothing");
    let dry_human = fx.layr(&viewer, ["sys", "sweep", "--dry-run"]).ok().unwrap().stdout;
    assert!(dry_human.contains("would scan 4 line(s)") && !dry_human.contains("recorded"), "{dry_human}");
    let cache: serde_json::Value =
        serde_json::from_str(&fx.layr(&viewer, ["--json", "cache", "sweep"]).ok().unwrap().stdout).unwrap();
    assert!(cache.get("line_activity").is_none(), "{cache}");
    assert_eq!(status()["unrecorded_overlap_lines"], serde_json::json!(siblings), "cache sweep records nothing");

    // A workspace the scan cannot read stays unrecorded, with the reason, and keeps its hint.
    let locked = fx.line("s3").join("pkg");
    let mode = |m: u32| std::os::unix::fs::PermissionsExt::from_mode(m);
    fs::set_permissions(&locked, mode(0o000)).unwrap();
    let partial: serde_json::Value =
        serde_json::from_str(&fx.layr(&viewer, ["--json", "sys", "sweep"]).ok().unwrap().stdout).unwrap();
    fs::set_permissions(&locked, mode(0o755)).unwrap();
    assert_eq!(partial["line_activity"]["recorded"], serde_json::json!(siblings[..3]), "{partial}");
    assert!(partial["line_activity"]["unrecorded"]["s3"].as_str().is_some_and(|why| !why.is_empty()), "{partial}");
    assert_eq!(status()["unrecorded_overlap_lines"], serde_json::json!(["s3"]));

    let swept: serde_json::Value =
        serde_json::from_str(&fx.layr(&viewer, ["--json", "sys", "sweep"]).ok().unwrap().stdout).unwrap();
    assert_eq!(swept["line_activity"]["recorded"], serde_json::json!(["s3"]), "{swept}");
    assert_eq!(status(), folded, "after the backfill the stale siblings fold as before the upgrade");
    let again: serde_json::Value =
        serde_json::from_str(&fx.layr(&viewer, ["--json", "sys", "sweep", "--dry-run"]).ok().unwrap().stdout).unwrap();
    assert_eq!(again["line_activity"]["lines"], serde_json::json!([]), "the backfill runs once");
}

/// Fixture: `viewer` edits `README.md`; each sibling committed its own `README.md` 14 days ago.
fn aged_siblings(label: &str, siblings: &[&str]) -> (RepoFixture, impl Fn(&RepoFixture) -> serde_json::Value) {
    let fx = RepoFixture::init(label, "app");
    fs::write(fx.main.join("README.md"), "base\n").unwrap();
    fs::create_dir_all(fx.main.join("pkg")).unwrap();
    fs::write(fx.main.join("pkg/a.txt"), "a\n").unwrap();
    fx.layr(&fx.main, ["snap", "-m", "seed"]).ok().unwrap();
    for name in siblings {
        fx.layr(&fx.main, ["fork", name]).ok().unwrap();
        fs::write(fx.line(name).join("README.md"), format!("{name}\n")).unwrap();
        fx.layr(&fx.line(name), ["snap", "-m", "sibling edit"]).ok().unwrap();
    }
    fx.layr(&fx.main, ["fork", "viewer"]).ok().unwrap();
    fs::write(fx.line("viewer").join("README.md"), "viewer\n").unwrap();
    (fx, |fx: &RepoFixture| {
        serde_json::from_str(&fx.layr(&fx.line("viewer"), ["--json", "status"]).ok().unwrap().stdout).unwrap()
    })
}

fn set_activity(fx: &RepoFixture, name: &str, at: Option<i64>) {
    let conn = rusqlite::Connection::open(fx.sb.home().join("projects/app/meta.sqlite")).unwrap();
    conn.execute("UPDATE lines SET write_activity_at = ?1 WHERE name = ?2", rusqlite::params![at, name]).unwrap();
}

fn activity(fx: &RepoFixture, name: &str) -> Option<i64> {
    let conn = rusqlite::Connection::open(fx.sb.home().join("projects/app/meta.sqlite")).unwrap();
    conn.query_row("SELECT write_activity_at FROM lines WHERE name = ?1", [name], |r| r.get(0)).unwrap()
}

fn sweep(fx: &RepoFixture, args: &[&str]) -> serde_json::Value {
    let out = fx.layr(&fx.line("viewer"), [&["--json", "sys", "sweep"], args].concat()).ok().unwrap();
    serde_json::from_str::<serde_json::Value>(&out.stdout).unwrap()["line_activity"].clone()
}

/// Replace the line's tracked `pkg/` by a symlink to a directory outside the workspace.
fn link_pkg_outside(fx: &RepoFixture, name: &str) {
    let outside = fx.sb.home().join(format!("outside-{name}"));
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("a.txt"), "outside\n").unwrap();
    fs::remove_dir_all(fx.line(name).join("pkg")).unwrap();
    std::os::unix::fs::symlink(&outside, fx.line(name).join("pkg")).unwrap();
}

fn age(fx: &RepoFixture) {
    let conn = rusqlite::Connection::open(fx.sb.home().join("projects/app/meta.sqlite")).unwrap();
    let old = layr_core::now_unix() - 14 * 86_400;
    conn.execute("UPDATE commits SET timestamp = ?1 WHERE message_blob = CAST('sibling edit' AS BLOB)", [old]).unwrap();
    conn.execute("UPDATE lines SET created_at = ?1 WHERE name NOT IN ('main', 'viewer')", [old]).unwrap();
}

/// Files that `git stash pop` and `undo --checkpoint` write back reactivate an aged sibling, even outside the overlapping path and without a scan of that sibling.
#[test]
fn stash_pop_and_checkpoint_rollback_reactivate_an_aged_sibling() {
    let (fx, status) = aged_siblings("stale-sibling-layr-writes", &["popped", "rolled"]);
    fs::write(fx.line("popped").join("notes.txt"), "stashed\n").unwrap();
    fx.layr(&fx.line("popped"), ["git", "stash", "push", "-m", "wip"]).ok().unwrap();
    let rolled = fx.line("rolled");
    fs::write(rolled.join("notes.txt"), "checkpointed\n").unwrap();
    let saved: serde_json::Value =
        serde_json::from_str(&fx.layr(&rolled, ["--json", "snap", "--checkpoint", "-m", "wip"]).ok().unwrap().stdout).unwrap();
    fs::remove_file(rolled.join("notes.txt")).unwrap();
    fx.layr(&rolled, ["status"]).ok().unwrap();
    age(&fx);
    assert_eq!(status(&fx)["stale_overlap_lines"], serde_json::json!(["popped", "rolled"]));

    fx.layr(&fx.line("popped"), ["git", "stash", "pop"]).ok().unwrap();
    assert_eq!(status(&fx)["stale_overlap_lines"], serde_json::json!(["rolled"]), "stash pop reactivates");
    let epoch = saved["epoch"].to_string();
    fx.layr(&rolled, ["undo", "--checkpoint", &epoch]).ok().unwrap();
    assert!(rolled.join("notes.txt").is_file());
    let after = status(&fx);
    assert!(after.get("stale_overlap_lines").is_none(), "rollback reactivates: {after}");
    assert_eq!(after["overlaps"]["README.md"], serde_json::json!(["popped", "rolled"]));
}

/// `layr undo` keeps the activity record of lines it leaves alone and clears it for a line whose files it rewrites.
#[test]
fn undo_keeps_untouched_activity_records() {
    let (fx, status) = aged_siblings("stale-sibling-undo", &["aged", "other"]);
    age(&fx);
    assert_eq!(status(&fx)["stale_overlap_lines"], serde_json::json!(["aged", "other"]));
    fs::write(fx.line("other").join("z.txt"), "z\n").unwrap();
    fx.layr(&fx.line("other"), ["snap", "-m", "other edit"]).ok().unwrap();
    assert_eq!(status(&fx)["stale_overlap_lines"], serde_json::json!(["aged"]));
    fx.layr(&fx.line("other"), ["undo"]).ok().unwrap();
    let conn = rusqlite::Connection::open(fx.sb.home().join("projects/app/meta.sqlite")).unwrap();
    let at = |name: &str| {
        conn.query_row("SELECT write_activity_at FROM lines WHERE name = ?1", [name], |r| r.get::<_, Option<i64>>(0)).unwrap()
    };
    assert_eq!((at("aged"), at("other")), (Some(0), None));
    let after = status(&fx);
    assert_eq!(after["stale_overlap_lines"], serde_json::json!(["aged"]), "{after}");
    assert_eq!(after["unrecorded_overlap_lines"], serde_json::json!(["other"]), "{after}");
}

/// Stash pop keeps an unrecorded line unrecorded, and checkpoint rollback keeps the untrusted record its own pre-rollback scan stored: only a trusted scan of the line can vouch for its other files.
#[test]
fn layr_writes_keep_untrusted_and_unrecorded_records() {
    let (fx, status) = aged_siblings("stale-sibling-layr-writes-keep", &["popped", "rolled"]);
    fs::write(fx.line("popped").join("notes.txt"), "stashed\n").unwrap();
    fx.layr(&fx.line("popped"), ["git", "stash", "push", "-m", "wip"]).ok().unwrap();
    let rolled = fx.line("rolled");
    fs::write(rolled.join("notes.txt"), "checkpointed\n").unwrap();
    let saved: serde_json::Value =
        serde_json::from_str(&fx.layr(&rolled, ["--json", "snap", "--checkpoint", "-m", "wip"]).ok().unwrap().stdout).unwrap();
    fs::remove_file(rolled.join("notes.txt")).unwrap();
    link_pkg_outside(&fx, "rolled");
    age(&fx);
    set_activity(&fx, "popped", None);

    fx.layr(&fx.line("popped"), ["git", "stash", "pop"]).ok().unwrap();
    fx.layr(&rolled, ["undo", "--checkpoint", &saved["epoch"].to_string()]).ok().unwrap();
    assert!(rolled.join("notes.txt").is_file());
    assert_eq!((activity(&fx, "popped"), activity(&fx, "rolled")), (None, Some(-1)));
    let after = status(&fx);
    assert_eq!(after["overlaps"]["README.md"], serde_json::json!(["popped", "rolled"]), "{after}");
    assert_eq!(after["unrecorded_overlap_lines"], serde_json::json!(["popped"]), "{after}");
}

/// A line whose dirty files sit under a symlinked parent records as untrusted, not the time of the file outside the workspace. It stays visible without the sweep hint, `layr undo` keeps the record on it, and `sys sweep` does not scan it again.
#[test]
fn untrusted_activity_stays_visible_and_is_not_rescanned() {
    let (fx, status) = aged_siblings("stale-sibling-untrusted", &["linked", "plain"]);
    link_pkg_outside(&fx, "linked");
    age(&fx);
    set_activity(&fx, "linked", None);

    let swept = sweep(&fx, &[]);
    assert_eq!(swept["untrusted"], serde_json::json!(["linked"]), "{swept}");
    assert_eq!(activity(&fx, "linked"), Some(-1));
    assert_eq!(sweep(&fx, &["--dry-run"])["lines"], serde_json::json!([]), "an untrusted line is not scanned again");

    let check = |why: &str| {
        let st = status(&fx);
        assert_eq!(st["stale_overlap_lines"], serde_json::json!(["plain"]), "{why}: {st}");
        assert_eq!(st["overlaps"]["README.md"], serde_json::json!(["linked"]), "{why}: {st}");
        assert!(st.get("unrecorded_overlap_lines").is_none(), "{why}: {st}");
        let human = fx.layr(&fx.line("viewer"), ["status"]).ok().unwrap().stdout;
        assert!(!human.contains("layr sys sweep"), "{why}: {human}");
    };
    check("after the sweep");
    fs::write(fx.line("plain").join("z.txt"), "z\n").unwrap();
    fx.layr(&fx.line("plain"), ["snap", "-m", "plain edit"]).ok().unwrap();
    fx.layr(&fx.line("plain"), ["undo"]).ok().unwrap();
    set_activity(&fx, "plain", Some(0));
    assert_eq!(activity(&fx, "linked"), Some(-1), "undo keeps the untrusted record of an untouched line");
    check("after undo");
}

/// `sys sweep` leaves a busy line and a line with a pending workspace operation unrecorded, with the reason; a `layr diff` during the pending operation records nothing either.
#[test]
fn sys_sweep_skips_busy_and_pending_lines() {
    let (fx, _) = aged_siblings("stale-sibling-sweep-skips", &["busy", "pending"]);
    fs::write(fx.line("pending").join("notes.txt"), "half done\n").unwrap();
    set_activity(&fx, "busy", None);
    set_activity(&fx, "pending", None);
    let db = rusqlite::Connection::open(fx.sb.home().join("projects/app/meta.sqlite")).unwrap();
    db.execute("UPDATE lines SET pending_from_heads_json = layer_heads_json WHERE name = 'pending'", []).unwrap();
    let repo = layr_core::Repo::open(fx.sb.home(), "app").unwrap();
    let lock = repo.try_lock_line_workspace("busy").unwrap();

    let swept = sweep(&fx, &[]);
    assert_eq!(
        swept["unrecorded"],
        serde_json::json!({"busy": "workspace is busy", "pending": "a workspace operation is pending"}),
        "{swept}"
    );
    fx.layr(&fx.line("pending"), ["diff"]).ok().unwrap();
    assert_eq!((activity(&fx, "busy"), activity(&fx, "pending")), (None, None), "a half-done operation is no evidence");

    drop(lock);
    db.execute("UPDATE lines SET pending_from_heads_json = NULL WHERE name = 'pending'", []).unwrap();
    assert_eq!(sweep(&fx, &[])["recorded"], serde_json::json!(["busy", "pending"]));
}
