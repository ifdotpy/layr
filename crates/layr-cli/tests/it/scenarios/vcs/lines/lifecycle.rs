//! Native (non-FUSE) line lifecycle scenarios: `fork`, legacy `line fork`, `close`,
//! legacy `line delete`, dirty-workspace refusal, `--force`, and listing/disk cleanup.

use std::fs;

use crate::support::{RepoFixture, layr_err, layr_json, layr_ok};

/// `fork` and legacy `line fork` inherit exact head & content; `close` and legacy `line delete`
/// refuse dirty lines without `--force` and remove closed lines from both listing and disk.
#[test]
fn native_line_fork_and_close_enforce_dirty_guard_and_cleanup() {
    let fx = RepoFixture::init("native-line-lifecycle", "app");
    fs::write(fx.main.join("app.rs"), "pub fn v() -> u32 { 1 }\n").unwrap();
    fx.layr(&fx.main, ["snap", "-m", "seed"]).ok().unwrap();
    let main_head = fx.layr(&fx.main, ["rev-parse", "@"]).ok().unwrap().stdout.trim().to_string();

    // 1. Primary `fork` inherits exact head and content.
    fx.layr(&fx.main, ["fork", "feat"]).ok().unwrap();
    let feat = fx.line("feat");
    assert_eq!(fs::read_to_string(feat.join("app.rs")).unwrap(), "pub fn v() -> u32 { 1 }\n");
    assert_eq!(
        fx.layr(&feat, ["rev-parse", "@"]).ok().unwrap().stdout.trim(),
        main_head
    );

    // Advance `feat`, then fork `feat2` from `feat` using legacy `line fork --from-line feat`
    // invoked from `main` (so ignoring `--from-line` would fork `main` instead of `feat`).
    fs::write(feat.join("app.rs"), "pub fn v() -> u32 { 2 }\n").unwrap();
    fx.layr(&feat, ["snap", "-m", "feat v2"]).ok().unwrap();
    let feat_head = fx.layr(&feat, ["rev-parse", "@"]).ok().unwrap().stdout.trim().to_string();
    assert_ne!(feat_head, main_head);

    layr_ok(fx.sb.home(), Some(&fx.main), &["line", "fork", "--from-line", "feat", "feat2"]);
    let feat2 = fx.line("feat2");
    assert_eq!(fs::read_to_string(feat2.join("app.rs")).unwrap(), "pub fn v() -> u32 { 2 }\n");
    assert_eq!(
        fx.layr(&feat2, ["rev-parse", "@"]).ok().unwrap().stdout.trim(),
        feat_head
    );

    let list_names = || -> Vec<String> {
        let lines: Vec<serde_json::Value> = layr_json(fx.sb.home(), Some(&fx.main), &["line", "list", "--json"]);
        lines.iter().filter_map(|l| l["name"].as_str().map(str::to_string)).collect()
    };

    // 2. Dirty `feat2` refuses `close` without `--force`, preserves unsaved bytes and listing, then closes with `--force`.
    fs::write(feat2.join("dirty.txt"), "unsaved\n").unwrap();
    let close_err = fx.layr(&fx.main, ["close", "feat2"]).fails().unwrap();
    let close_msg = format!("{}{}", close_err.stdout, close_err.stderr);
    assert!(
        close_msg.contains("uncommitted changes") && close_msg.contains("--force"),
        "expected dirty-close refusal diagnostic, got: {close_msg}"
    );
    assert!(feat2.exists(), "dirty line must remain on disk after refused close");
    assert_eq!(fs::read_to_string(feat2.join("dirty.txt")).unwrap(), "unsaved\n");
    assert!(list_names().iter().any(|n| n == "feat2"), "refused line must remain in line list");
    fx.layr(&fx.main, ["close", "feat2", "--force"]).ok().unwrap();
    assert!(!feat2.exists(), "closed line directory must be removed from disk");

    // 3. Dirty `feat` refuses legacy `line delete` without `--force`, preserves unsaved bytes and listing, succeeds with `--force`.
    fs::write(feat.join("wip.txt"), "wip\n").unwrap();
    let del_err = layr_err(fx.sb.home(), Some(&fx.main), &["line", "delete", "feat"]);
    let del_msg = format!(
        "{}{}",
        String::from_utf8_lossy(&del_err.stdout),
        String::from_utf8_lossy(&del_err.stderr)
    );
    assert!(
        del_msg.contains("uncommitted changes") && del_msg.contains("--force"),
        "expected dirty line-delete refusal diagnostic, got: {del_msg}"
    );
    assert!(feat.exists(), "dirty line must remain after refused line delete");
    assert_eq!(fs::read_to_string(feat.join("wip.txt")).unwrap(), "wip\n");
    assert!(list_names().iter().any(|n| n == "feat"), "refused line must remain in line list");
    layr_ok(fx.sb.home(), Some(&fx.main), &["line", "delete", "feat", "--force"]);
    assert!(!feat.exists(), "deleted line directory must be removed from disk");

    // 4. Only `main` remains in `line list --json`.
    assert_eq!(list_names(), vec!["main"]);
}
