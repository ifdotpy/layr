use std::fs;
use crate::support::{assert_ok, run_layr, tmp_dir};

#[test]
fn e2e_p2_path_snap_private_layer_rebase_and_readonly_gate_inspect() {
    let home = tmp_dir("p2-guards");
    assert_ok(&run_layr(&home, None, &["init", "app"]), "init");
    let main_dir = home.join("projects/app/lines/main");
    fs::write(main_dir.join("app.rs"), "pub fn v() -> i32 { 1 }\n").unwrap();
    fs::write(main_dir.join(".env"), "TOKEN=dev\n").unwrap();
    assert_ok(&run_layr(&home, Some(&main_dir), &["snap", "-m", "init"]), "init snap");

    // Pre-existing feature line created BEFORE `private` layer exists
    assert_ok(&run_layr(&home, Some(&main_dir), &["line", "new", "feat-old", "--from", "main"]), "fork feat-old");
    let feat_dir = home.join("projects/app/lines/feat-old");

    // Retroactively add E2EE private layer matching `.env*`
    assert_ok(
        &run_layr(&home, Some(&main_dir), &["layer", "create", "private", "--paths", ".env*"]),
        "layer create private",
    );
    assert_ok(&run_layr(&home, Some(&main_dir), &["snap", "--layer", "private", "-m", "init env"]), "snap priv");
    assert_ok(&run_layr(&home, Some(&main_dir), &["snap", "--layer", "main", "-m", "drop env from main"]), "snap main");

    // 1. Path-filtered `snap` on `main` file succeeds WITHOUT `--layer main` even with dirty `.env.local` in `private`
    fs::write(feat_dir.join(".env.local"), "SECRET=xyz\n").unwrap();
    fs::write(feat_dir.join("app.rs"), "pub fn v() -> i32 { 2 }\n").unwrap();
    assert_ok(
        &run_layr(&home, Some(&feat_dir), &["snap", "-m", "feat: update app", "app.rs"]),
        "path-filtered snap without --layer",
    );

    // 2. Pre-existing line with `.env` re-routed + dirty `.env.local` in `private` can rebase & land cleanly,
    //    and `.env` / `.env.local` remain intact on disk without leaking into `main`.
    assert_ok(&run_layr(&home, Some(&feat_dir), &["git", "rebase", "main"]), "rebase with private dirty");
    assert_eq!(fs::read_to_string(feat_dir.join(".env")).unwrap(), "TOKEN=dev\n");
    assert_eq!(fs::read_to_string(feat_dir.join(".env.local")).unwrap(), "SECRET=xyz\n");
    assert_ok(&run_layr(&home, Some(&feat_dir), &["land"]), "land feat-old");
    assert!(!main_dir.join(".env.local").exists(), ".env.local must not leak to main");

    // 3. `trust gate <ref>` without mutating flags is read-only inspect (never wipes required checks!)
    assert_ok(
        &run_layr(&home, Some(&main_dir), &["trust", "gate", "refs/heads/main", "--require", "smoke"]),
        "set gate",
    );
    let shown = assert_ok(
        &run_layr(&home, Some(&main_dir), &["--json", "trust", "gate", "refs/heads/main"]),
        "inspect gate",
    );
    let shown_v: serde_json::Value = serde_json::from_str(&shown).unwrap();
    assert_eq!(shown_v["checks"], serde_json::json!(["smoke"]), "bare trust gate must inspect, not wipe");
    let cleared = assert_ok(
        &run_layr(&home, Some(&main_dir), &["--json", "trust", "gate", "refs/heads/main", "--clear"]),
        "clear gate",
    );
    let cleared_v: serde_json::Value = serde_json::from_str(&cleared).unwrap();
    assert_eq!(cleared_v["checks"], serde_json::json!([]));

    let _ = fs::remove_dir_all(&home);
}
