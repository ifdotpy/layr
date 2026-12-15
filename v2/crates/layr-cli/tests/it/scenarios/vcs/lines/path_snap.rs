use std::fs;
use crate::support::{layr_ok, tmp_dir};

#[test]
fn e2e_p2_path_snap_private_layer_rebase_and_readonly_gate_inspect() {
    let home = tmp_dir("p2-guards");
    layr_ok(&home, None, &["init", "app"]);
    let main_dir = home.join("projects/app/lines/main");
    fs::write(main_dir.join("app.rs"), "pub fn v() -> i32 { 1 }\n").unwrap();
    fs::write(main_dir.join(".env"), "TOKEN=dev\n").unwrap();
    layr_ok(&home, Some(&main_dir), &["snap", "-m", "init"]);

    // Pre-existing feature line created BEFORE `private` layer exists
    layr_ok(&home, Some(&main_dir), &["line", "new", "feat-old", "--from", "main"]);
    let feat_dir = home.join("projects/app/lines/feat-old");

    // Retroactively add E2EE private layer matching `.env*`
    layr_ok(&home, Some(&main_dir), &["layer", "create", "private", "--paths", ".env*"]);
    layr_ok(&home, Some(&main_dir), &["snap", "--layer", "private", "-m", "init env"]);
    layr_ok(&home, Some(&main_dir), &["snap", "--layer", "main", "-m", "drop env from main"]);

    // 1. Path-filtered `snap` on `main` file succeeds WITHOUT `--layer main` even with dirty `.env.local` in `private`
    fs::write(feat_dir.join(".env.local"), "SECRET=xyz\n").unwrap();
    fs::write(feat_dir.join("app.rs"), "pub fn v() -> i32 { 2 }\n").unwrap();
    layr_ok(&home, Some(&feat_dir), &["snap", "-m", "feat: update app", "app.rs"]);

    // 2. Pre-existing line with `.env` re-routed + dirty `.env.local` in `private` can rebase & land cleanly,
    //    and `.env` / `.env.local` remain intact on disk without leaking into `main`.
    layr_ok(&home, Some(&feat_dir), &["git", "rebase", "main"]);
    assert_eq!(fs::read_to_string(feat_dir.join(".env")).unwrap(), "TOKEN=dev\n");
    assert_eq!(fs::read_to_string(feat_dir.join(".env.local")).unwrap(), "SECRET=xyz\n");
    layr_ok(&home, Some(&feat_dir), &["land"]);
    assert!(!main_dir.join(".env.local").exists(), ".env.local must not leak to main");

    // 3. `trust gate <ref>` without mutating flags is read-only inspect (never wipes required checks!)
    layr_ok(&home, Some(&main_dir), &["trust", "gate", "refs/heads/main", "--require", "smoke"]);
    let shown = layr_ok(&home, Some(&main_dir), &["--json", "trust", "gate", "refs/heads/main"]);
    let shown_v: serde_json::Value = serde_json::from_str(&shown).unwrap();
    assert_eq!(shown_v["checks"], serde_json::json!(["smoke"]), "bare trust gate must inspect, not wipe");
    let cleared = layr_ok(&home, Some(&main_dir), &["--json", "trust", "gate", "refs/heads/main", "--clear"]);
    let cleared_v: serde_json::Value = serde_json::from_str(&cleared).unwrap();
    assert_eq!(cleared_v["checks"], serde_json::json!([]));

    let _ = fs::remove_dir_all(&home);
}
