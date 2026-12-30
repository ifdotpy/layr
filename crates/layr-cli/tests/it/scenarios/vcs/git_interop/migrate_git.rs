//! Fail-closed regression test for retired legacy per-line `.git` mirrors.
//! Any project lacking `common.git` MUST refuse to open or mutate with an explicit
//! migration instruction (never silently ignoring or corrupting another developer's repo).

use crate::support::{layr_bin, sandbox};
use std::fs;

#[test]
fn retired_per_line_git_layout_fails_closed_with_migration_guidance() {
    let sb = sandbox("retired-git-layout");
    sb.layr(layr_bin(), None, ["new", "legacy"]).ok().unwrap();
    let project_dir = sb.home().join("projects/legacy");
    let main = project_dir.join("lines/main");

    // Simulate a legacy pre-common.git project by replacing common.git with a per-line `.git` dir.
    fs::remove_dir_all(project_dir.join("common.git")).unwrap();
    let _ = fs::remove_file(main.join(".git"));
    fs::create_dir_all(main.join(".git")).unwrap();

    // 1. Read/write commands fail closed with clear upgrade instructions.
    for args in [vec!["status"], vec!["git", "ref", "native"], vec!["git", "ref", "import", "--dry-run"]] {
        let out = sb.layr(layr_bin(), Some(&main), &args).run().unwrap();
        assert!(!out.success, "`layr {args:?}` must refuse retired legacy layout");
        assert!(
            out.stderr.contains("layr sys update --version v2.23.0 --target /tmp/layr-2.23.0")
                && out.stderr.contains("sys migrate-git --apply")
                && !out.stderr.contains("v2.23.x"),
            "expected exact v2.23.0 migration instruction in stderr for `layr {args:?}`, got: {}",
            out.stderr
        );
    }

    // 2. `layr sys doctor` succeeds read-only and surfaces the warning clearly.
    let doc = sb.layr(layr_bin(), None, ["sys", "doctor"]).ok().unwrap();
    assert!(
        doc.stdout.contains("retired per-line .git mirrors") && doc.stdout.contains("v2.23.0") && !doc.stdout.contains("v2.23.x"),
        "expected doctor warning for legacy layout, got:\n{}",
        doc.stdout
    );
}
