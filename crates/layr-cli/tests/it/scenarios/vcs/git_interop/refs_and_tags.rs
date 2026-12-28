//! End-to-end `layr git ref` (`set`, `list`, `delete`) and `layr git tag` CLI scenarios.
// # ci: macos overlayfs

use std::fs;

use crate::support::{layr_bin, sandbox};

/// Create, list, and delete mutable refs while verifying tags remain immutable.
#[test]
fn git_ref_and_tag_lifecycle() {
    let sb = sandbox("git-ref-tag");
    sb.layr(layr_bin(), None, ["init", "demo"]).ok().unwrap();
    let main = sb.home().join("projects/demo/lines/main");
    fs::write(main.join("hello.txt"), "hi\n").unwrap();
    sb.layr(layr_bin(), Some(&main), ["snap", "-m", "initial"]).ok().unwrap();

    sb.layr(layr_bin(), Some(&main), ["git", "tag", "v0.1.0"])
        .ok()
        .unwrap();
    sb.layr(layr_bin(), Some(&main), ["git", "ref", "set", "refs/heads/scratch", "@"])
        .ok()
        .unwrap();

    let refs = sb
        .layr(layr_bin(), Some(&main), ["git", "ref", "list", "--json"])
        .ok()
        .unwrap();
    assert!(refs.stdout.contains("refs/tags/v0.1.0"), "missing tag: {}", refs.stdout);
    assert!(refs.stdout.contains("refs/heads/scratch"), "missing ref: {}", refs.stdout);

    // Immutable tag cannot be deleted; mutable branch ref can.
    let del_tag = sb
        .layr(layr_bin(), Some(&main), ["git", "ref", "delete", "refs/tags/v0.1.0"])
        .run()
        .unwrap();
    assert!(!del_tag.success && del_tag.stderr.contains("immutable"), "got stderr: {}", del_tag.stderr);

    sb.layr(layr_bin(), Some(&main), ["git", "ref", "delete", "refs/heads/scratch"])
        .ok()
        .unwrap();

    let after = sb
        .layr(layr_bin(), Some(&main), ["git", "ref", "list", "--json"])
        .ok()
        .unwrap();
    assert!(
        !after.stdout.contains("refs/heads/scratch"),
        "deleted ref still listed: {}",
        after.stdout
    );
}

/// Landing `main` while an older FUSE line has `main` checked out preserves HEAD and warns with age plus detach/remount hints.
#[test]
#[cfg(unix)]
fn live_fuse_line_on_main_warns_with_age_and_detach_hint() {
    let sb = sandbox("fuse-main-warn");
    sb.layr(layr_bin(), None, ["init", "demo"]).ok().unwrap();
    crate::support::legacy_mirrors(&layr_core::Repo::open(sb.home(), "demo").unwrap());
    let main = sb.home().join("projects/demo/lines/main");
    fs::write(main.join("a.txt"), "base\n").unwrap();
    sb.layr(layr_bin(), Some(&main), ["snap", "-m", "base"]).ok().unwrap();
    sb.layr(layr_bin(), Some(&main), ["fork", "stale-fuse"]).ok().unwrap();
    let stale = sb.home().join("projects/demo/lines/stale-fuse");

    // Simulate a 12-day-old attached FUSE line (live `.git` link -> mirror) whose mirror HEAD points at `refs/heads/main`.
    let repo = layr_core::Repo::open(sb.home(), "demo").unwrap();
    let rec = repo.get_line("stale-fuse").unwrap().unwrap();
    let mirror = repo.project_dir.join("git").join(format!("{}.git", rec.storage_key()));
    fs::create_dir_all(mirror.parent().unwrap()).unwrap();
    fs::rename(stale.join(".git"), &mirror).unwrap();
    std::os::unix::fs::symlink(&mirror, stale.join(".git")).unwrap();
    fs::write(mirror.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    let old_ts = layr_core::now_unix() - 12 * 86_400;
    let conn = rusqlite::Connection::open(repo.project_dir.join("meta.sqlite")).unwrap();
    conn.execute("UPDATE lines SET mount_kind = 'fuse', is_attached = 1, created_at = ?1 WHERE name = 'stale-fuse'", [old_ts]).unwrap();
    drop(conn);

    sb.layr(layr_bin(), Some(&main), ["fork", "work"]).ok().unwrap();
    let work = sb.home().join("projects/demo/lines/work");
    fs::write(work.join("a.txt"), "next\n").unwrap();
    sb.layr(layr_bin(), Some(&work), ["snap", "-m", "next"]).ok().unwrap();
    let landed = sb.layr(layr_bin(), Some(&work), ["land", "--close"]).ok().unwrap();
    assert!(landed.stderr.contains("warning: main is checked out in live line 'stale-fuse' (12d old), preserving HEAD"), "{}", landed.stderr);
    assert!(landed.stderr.contains("layr close stale-fuse") && landed.stderr.contains("checkout --detach"), "{}", landed.stderr);
    assert_eq!(fs::read_to_string(mirror.join("HEAD")).unwrap().trim(), "ref: refs/heads/main");

    // When the FUSE line is offline (no managed `.git` link), suggest remount instead of `git -C`.
    fs::remove_file(stale.join(".git")).unwrap();
    sb.layr(layr_bin(), Some(&main), ["fork", "work2"]).ok().unwrap();
    let work2 = sb.home().join("projects/demo/lines/work2");
    fs::write(work2.join("a.txt"), "next2\n").unwrap();
    sb.layr(layr_bin(), Some(&work2), ["snap", "-m", "next2"]).ok().unwrap();
    let landed2 = sb.layr(layr_bin(), Some(&work2), ["land", "--close"]).ok().unwrap();
    assert!(landed2.stderr.contains("remount and detach HEAD") && !landed2.stderr.contains("git -C"), "{}", landed2.stderr);
}

/// List and import native-only Git refs (tags, nested tags, blob tags, unknown history) so `layr close` succeeds.
#[test]
fn native_ref_list_and_import_unblocks_close() {
    let sb = sandbox("native-ref-import");
    sb.layr(layr_bin(), None, ["init", "demo"]).ok().unwrap();
    crate::support::legacy_mirrors(&layr_core::Repo::open(sb.home(), "demo").unwrap());
    let main = sb.home().join("projects/demo/lines/main");
    fs::write(main.join("a.txt"), "v1\n").unwrap();
    sb.layr(layr_bin(), Some(&main), ["snap", "-m", "base"]).ok().unwrap();
    let base_oid = sb.layr(layr_bin(), Some(&main), ["git", "rev-parse", "@"]).ok().unwrap().stdout.trim().to_string();

    sb.layr(layr_bin(), Some(&main), ["fork", "w"]).ok().unwrap();
    sb.layr(layr_bin(), Some(&main), ["fork", "w2"]).ok().unwrap();
    let w = sb.home().join("projects/demo/lines/w");
    let w2 = sb.home().join("projects/demo/lines/w2");

    let git = |dir: &std::path::Path, args: &[&str]| -> String {
        let out = std::process::Command::new("git")
            .current_dir(dir)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "")
            .args(["-c", "user.name=T", "-c", "user.email=t@e"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {:?} failed: {}", args, String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };

    // 1. Lightweight tag on known commit (in w2) + annotated tag on known commit (in w).
    git(&w2, &["tag", "archive/light-known", &base_oid]);
    git(&w, &["tag", "-a", "archive/ann-known", "-m", "annotated known", &base_oid]);
    let ann_known_oid = git(&w, &["rev-parse", "refs/tags/archive/ann-known"]);

    // 2. Native 2-commit history unknown to Layr, tagged with lightweight, annotated, nested tag, and blob tag.
    git(&w, &["checkout", "-qb", "tmp-native"]);
    fs::write(w.join("hist1.txt"), "h1\n").unwrap();
    git(&w, &["add", "hist1.txt"]);
    git(&w, &["commit", "-qm", "native commit 1"]);
    fs::write(w.join("hist2.txt"), "h2\n").unwrap();
    git(&w, &["add", "hist2.txt"]);
    git(&w, &["commit", "-qm", "native commit 2"]);
    let native_tip = git(&w, &["rev-parse", "HEAD"]);
    let native_blob = git(&w, &["rev-parse", "HEAD:hist2.txt"]);
    git(&w, &["tag", "archive/light-unknown", &native_tip]);
    git(&w, &["tag", "-a", "archive/ann-unknown", "-m", "annotated unknown", &native_tip]);
    let ann_unknown_oid = git(&w, &["rev-parse", "refs/tags/archive/ann-unknown"]);
    git(&w, &["tag", "-a", "archive/nested", "-m", "outer tag", &ann_unknown_oid]);
    let nested_oid = git(&w, &["rev-parse", "refs/tags/archive/nested"]);
    git(&w, &["tag", "-a", "archive/blob-tag", "-m", "tag on blob", &native_blob]);
    git(&w, &["checkout", "-q", "w"]);
    git(&w, &["branch", "-D", "tmp-native"]);

    // 3. `layr close w` refuses, lists multiple refs (does not stop at first), and names the real command.
    let close_err = sb.layr(layr_bin(), Some(&main), ["close", "w"]).run().unwrap();
    assert!(!close_err.success);
    assert!(close_err.stderr.contains("layr git ref import --line w"), "stderr: {}", close_err.stderr);
    assert!(close_err.stderr.contains("5 native-only Git refs"), "stderr: {}", close_err.stderr);

    // 4. `layr git ref native` lists ALL native-only refs across BOTH lines (read-only).
    let listed = sb.layr(layr_bin(), Some(&main), ["git", "ref", "native", "--json"]).ok().unwrap();
    let rows: Vec<serde_json::Value> = serde_json::from_str(&listed.stdout).unwrap();
    assert_eq!(rows.len(), 6, "expected 5 in w + 1 in w2: {rows:#?}");
    assert!(rows.iter().any(|r| r["line"] == "w2" && r["name"] == "refs/tags/archive/light-known"));
    let ann_row = rows.iter().find(|r| r["name"] == "refs/tags/archive/ann-unknown").unwrap();
    assert_eq!(ann_row["kind"], "tag");
    assert_eq!(ann_row["oid"], ann_unknown_oid);
    assert_eq!(ann_row["peeled_oid"], native_tip);
    assert_eq!(ann_row["peeled_kind"], "commit");

    // 5. `--dry-run` previews without recording anything.
    let dry = sb.layr(layr_bin(), Some(&main), ["git", "ref", "import", "--line", "w", "--dry-run"]).ok().unwrap();
    assert!(dry.stdout.contains("Would import refs/tags/archive/ann-unknown"), "stdout: {}", dry.stdout);
    assert!(dry.stdout.contains("without `--branch` publishes every recorded tag"), "stdout: {}", dry.stdout);
    let still = sb.layr(layr_bin(), Some(&main), ["git", "ref", "native", "w", "--json"]).ok().unwrap();
    assert_eq!(serde_json::from_str::<Vec<serde_json::Value>>(&still.stdout).unwrap().len(), 5);

    // 6. Selective import imports only the requested ref and prints the exact full ref deletion hint.
    let one = sb.layr(layr_bin(), Some(&main), ["git", "ref", "import", "--line", "w", "refs/tags/archive/ann-known"]).ok().unwrap();
    assert!(one.stdout.contains("without `--branch` publishes every recorded tag"), "stdout: {}", one.stdout);
    assert!(one.stdout.contains("layr git ref delete refs/tags/archive/ann-known"), "stdout: {}", one.stdout);
    let rem = sb.layr(layr_bin(), Some(&main), ["git", "ref", "native", "w", "--json"]).ok().unwrap();
    assert_eq!(serde_json::from_str::<Vec<serde_json::Value>>(&rem.stdout).unwrap().len(), 4);

    // 7. Full import of remaining refs in `w` imports objects, 2-commit history, and tag objects.
    let imp = sb.layr(layr_bin(), Some(&main), ["git", "ref", "import", "--line", "w"]).ok().unwrap();
    assert!(imp.stdout.contains("Imported 4 ref(s)"), "stdout: {}", imp.stdout);
    assert!(imp.stdout.contains("without `--branch` publishes every recorded tag"), "stdout: {}", imp.stdout);
    assert!(!imp.stdout.contains("refs/tags/<name>"), "multi-tag notice must use a real ref name: {}", imp.stdout);
    assert!(imp.stdout.contains("layr git ref delete refs/tags/archive/"), "stdout: {}", imp.stdout);
    assert_eq!(
        serde_json::from_str::<Vec<serde_json::Value>>(
            &sb.layr(layr_bin(), Some(&main), ["git", "ref", "native", "w", "--json"]).ok().unwrap().stdout
        ).unwrap().len(),
        0
    );

    // 8. Annotated and nested tags peel to their commit in rev-parse and log.
    assert_eq!(
        sb.layr(layr_bin(), Some(&main), ["git", "rev-parse", "archive/ann-unknown"]).ok().unwrap().stdout.trim(),
        native_tip
    );
    assert_eq!(
        sb.layr(layr_bin(), Some(&main), ["git", "rev-parse", "archive/nested"]).ok().unwrap().stdout.trim(),
        native_tip
    );
    let log = sb.layr(layr_bin(), Some(&main), ["log", "archive/ann-unknown", "-n", "5"]).ok().unwrap();
    assert!(log.stdout.contains("native commit 2") && log.stdout.contains("native commit 1"), "log: {}", log.stdout);

    // 9. `layr close w` now succeeds without `--force`, and GC preserves imported tag objects + history.
    sb.layr(layr_bin(), Some(&main), ["close", "w"]).ok().unwrap();
    sb.layr(layr_bin(), Some(&main), ["sys", "gc", "--grace-secs", "0"]).ok().unwrap();
    let repo = layr_core::Repo::open(sb.home(), "demo").unwrap();
    assert_eq!(repo.get_ref("main", "refs/tags/archive/ann-known").unwrap().unwrap().target_oid, ann_known_oid);
    assert_eq!(repo.get_ref("main", "refs/tags/archive/nested").unwrap().unwrap().target_oid, nested_oid);
    assert_eq!(repo.pool.get_git_object(&layr_objects::GitOid::from_hex(&ann_unknown_oid).unwrap()).unwrap().0, layr_objects::GitObjKind::Tag);
    assert_eq!(repo.pool.get_git_object(&layr_objects::GitOid::from_hex(&nested_oid).unwrap()).unwrap().0, layr_objects::GitObjKind::Tag);
    assert!(repo.get_commit(&native_tip).unwrap().is_some());

    // 10. Imported tags are mutable by default so unwanted tags can be deleted before pushing to a Git remote,
    //     and remaining annotated tags push cleanly to a bare Git remote.
    sb.layr(layr_bin(), Some(&main), ["git", "ref", "delete", "refs/tags/archive/blob-tag"]).ok().unwrap();
    let bare = sb.home().join("bare-remote.git");
    std::process::Command::new("git").args(["init", "--bare", "-q"]).arg(&bare).status().unwrap();
    sb.layr(layr_bin(), Some(&main), ["trust", "remote", "add", "--local", "origin", bare.to_str().unwrap()]).ok().unwrap();
    sb.layr(layr_bin(), Some(&main), ["push", "origin"]).ok().unwrap();
    assert_eq!(git(&bare, &["rev-parse", "refs/tags/archive/ann-unknown"]), ann_unknown_oid);
    assert_eq!(git(&bare, &["cat-file", "-t", "refs/tags/archive/ann-unknown"]), "tag");

    // 11. Importing a tag that conflicts with an existing immutable Layr tag fails closed.
    sb.layr(layr_bin(), Some(&main), ["git", "tag", "archive/conflict", "@"]).ok().unwrap();
    git(&w2, &["tag", "-a", "archive/conflict", "-m", "native ann", &base_oid]);
    let conflict = sb.layr(layr_bin(), Some(&main), ["git", "ref", "import", "--line", "w2", "refs/tags/archive/conflict"]).run().unwrap();
    assert!(!conflict.success && conflict.stderr.contains("already exists in Layr"), "stderr: {}", conflict.stderr);

    // Importing the non-conflicting lightweight tag in w2 still succeeds, and `layr undo --op` reverts it.
    sb.layr(layr_bin(), Some(&main), ["git", "ref", "import", "--line", "w2", "refs/tags/archive/light-known"]).ok().unwrap();
    assert_eq!(repo.get_ref("main", "refs/tags/archive/light-known").unwrap().unwrap().target_oid, base_oid);
    let ops: Vec<serde_json::Value> = serde_json::from_str(&sb.layr(layr_bin(), Some(&main), ["undo", "--log", "--json"]).ok().unwrap().stdout).unwrap();
    let op_id = ops[0]["op_id"].as_str().unwrap();
    sb.layr(layr_bin(), Some(&main), ["undo", "--op", op_id]).ok().unwrap();
    assert!(repo.get_ref("main", "refs/tags/archive/light-known").unwrap().is_none());

    // 12. Symbolic refs and active line branches are refused on import.
    git(&w2, &["symbolic-ref", "refs/tags/archive/sym", "refs/heads/main"]);
    let sym_err = sb.layr(layr_bin(), Some(&main), ["git", "ref", "import", "--line", "w2", "refs/tags/archive/sym"]).run().unwrap();
    assert!(!sym_err.success && sym_err.stderr.contains("symbolic Git ref"), "stderr: {}", sym_err.stderr);
    git(&w2, &["symbolic-ref", "-d", "refs/tags/archive/sym"]);
    fs::write(w2.join("drifted.txt"), "drift\n").unwrap();
    git(&w2, &["add", "drifted.txt"]);
    git(&w2, &["commit", "-qm", "drifted native commit on w2"]);
    let branch_err = sb.layr(layr_bin(), Some(&main), ["git", "ref", "import", "--line", "w2", "refs/heads/w2"]).run().unwrap();
    assert!(!branch_err.success && branch_err.stderr.contains("active line branch"), "stderr: {}", branch_err.stderr);

    // 13. An imported annotated tag blocks `--amend` on its peeled target commit even when no other ref holds it.
    sb.layr(layr_bin(), Some(&main), ["close", "--force", "w2"]).ok().unwrap();
    fs::write(main.join("b.txt"), "v2\n").unwrap();
    sb.layr(layr_bin(), Some(&main), ["snap", "-m", "v2"]).ok().unwrap();
    let v2_oid = sb.layr(layr_bin(), Some(&main), ["git", "rev-parse", "@"]).ok().unwrap().stdout.trim().to_string();
    git(&main, &["tag", "-a", "archive/hold-v2", "-m", "hold v2", &v2_oid]);
    sb.layr(layr_bin(), Some(&main), ["git", "ref", "import", "--line", "main", "refs/tags/archive/hold-v2"]).ok().unwrap();
    let amend = sb.layr(layr_bin(), Some(&main), ["snap", "--amend", "-m", "rewrite tagged"]).run().unwrap();
    assert!(!amend.success && amend.stderr.contains("refs/tags/archive/hold-v2"), "amend stderr: {}", amend.stderr);

    // 14. Custom ref pointing to a known commit (`refs/keep/archive`) is listed and importable,
    //     and `--immutable` omits deletion advice.
    git(&main, &["update-ref", "refs/keep/archive", &v2_oid]);
    let listed_keep = sb.layr(layr_bin(), Some(&main), ["git", "ref", "native", "--json"]).ok().unwrap();
    assert!(listed_keep.stdout.contains("refs/keep/archive"), "stdout: {}", listed_keep.stdout);
    sb.layr(layr_bin(), Some(&main), ["git", "ref", "import", "--line", "main", "refs/keep/archive"]).ok().unwrap();
    assert_eq!(repo.get_ref("main", "refs/keep/archive").unwrap().unwrap().target_oid, v2_oid);
    git(&main, &["tag", "archive/imm-tag", &v2_oid]);
    let imm_out = sb.layr(layr_bin(), Some(&main), ["git", "ref", "import", "--line", "main", "--immutable", "refs/tags/archive/imm-tag"]).ok().unwrap();
    assert!(imm_out.stdout.contains("without `--branch` publishes every recorded tag"), "stdout: {}", imm_out.stdout);
    assert!(!imm_out.stdout.contains("layr git ref delete"), "immutable import must not suggest delete: {}", imm_out.stdout);

    // 15. A 17-deep nested tag chain imports and peels cleanly.
    let mut cur_oid = v2_oid.clone();
    for i in 1..=17 {
        let tname = format!("archive/deep-{i}");
        git(&main, &["tag", "-a", &tname, "-m", &format!("layer {i}"), &cur_oid]);
        cur_oid = git(&main, &["rev-parse", &format!("refs/tags/{tname}")]);
    }
    sb.layr(layr_bin(), Some(&main), ["git", "ref", "import", "--line", "main", "refs/tags/archive/deep-17"]).ok().unwrap();
    assert_eq!(
        sb.layr(layr_bin(), Some(&main), ["git", "rev-parse", "archive/deep-17"]).ok().unwrap().stdout.trim(),
        v2_oid
    );
}

/// Shared-git worktree-private refs block `layr close`, listing/dry-run write zero files, and symlinked `.git` is refused.
#[test]
fn native_ref_shared_worktree_readonly_and_symlink_guards() {
    let sb = sandbox("native-ref-guards");
    sb.layr(layr_bin(), None, ["init", "demo"]).ok().unwrap();
    let main = sb.home().join("projects/demo/lines/main");
    fs::write(main.join("a.txt"), "v1\n").unwrap();
    sb.layr(layr_bin(), Some(&main), ["snap", "-m", "base"]).ok().unwrap();
    sb.layr(layr_bin(), Some(&main), ["fork", "wt"]).ok().unwrap();
    let wt = sb.home().join("projects/demo/lines/wt");

    let git = |dir: &std::path::Path, args: &[&str]| -> String {
        let out = std::process::Command::new("git")
            .current_dir(dir)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "")
            .args(["-c", "user.name=T", "-c", "user.email=t@e"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {:?} failed: {}", args, String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };

    // 1. Worktree-private ref (`refs/worktree/keep`) in a shared-git worktree blocks close until imported.
    let head = git(&wt, &["rev-parse", "HEAD"]);
    git(&wt, &["update-ref", "refs/worktree/keep", &head]);
    let close_err = sb.layr(layr_bin(), Some(&main), ["close", "wt"]).run().unwrap();
    assert!(!close_err.success && close_err.stderr.contains("refs/worktree/keep"), "stderr: {}", close_err.stderr);

    // 2. Listing and `--dry-run` perform zero writes across the entire project directory.
    let proj_dir = sb.home().join("projects/demo");
    let snap_tree = |root: &std::path::Path| -> std::collections::BTreeMap<std::path::PathBuf, (u64, Option<std::time::SystemTime>)> {
        let mut out = std::collections::BTreeMap::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(d) = stack.pop() {
            if let Ok(rd) = fs::read_dir(&d) {
                for e in rd.flatten() {
                    let p = e.path();
                    if let Ok(m) = fs::symlink_metadata(&p) {
                        out.insert(p.clone(), (m.len(), m.modified().ok()));
                        if m.is_dir() { stack.push(p); }
                    }
                }
            }
        }
        out
    };
    let before = snap_tree(&proj_dir);
    let listed = sb.layr(layr_bin(), Some(&main), ["git", "ref", "native", "--json"]).ok().unwrap();
    assert!(listed.stdout.contains("refs/worktree/keep"), "stdout: {}", listed.stdout);
    let dry = sb.layr(layr_bin(), Some(&main), ["git", "ref", "import", "--line", "wt", "--dry-run"]).ok().unwrap();
    assert!(dry.stdout.contains("Would import refs/worktree/keep"), "stdout: {}", dry.stdout);
    assert_eq!(before, snap_tree(&proj_dir), "read-only list and dry-run must not write or touch files");

    // 3. Importing `refs/worktree/keep` unblocks closing the shared worktree.
    sb.layr(layr_bin(), Some(&main), ["git", "ref", "import", "--line", "wt", "refs/worktree/keep"]).ok().unwrap();
    sb.layr(layr_bin(), Some(&main), ["close", "wt"]).ok().unwrap();

    // 4. Legacy mirror replaced by a symlink to an unrelated Git repo is rejected fail-closed.
    #[cfg(unix)]
    {
        let sb2 = sandbox("native-ref-symlink");
        sb2.layr(layr_bin(), None, ["init", "demo"]).ok().unwrap();
        crate::support::legacy_mirrors(&layr_core::Repo::open(sb2.home(), "demo").unwrap());
        let m2 = sb2.home().join("projects/demo/lines/main");
        fs::write(m2.join("a.txt"), "v1\n").unwrap();
        sb2.layr(layr_bin(), Some(&m2), ["snap", "-m", "base"]).ok().unwrap();
        sb2.layr(layr_bin(), Some(&m2), ["fork", "evil"]).ok().unwrap();
        let evil = sb2.home().join("projects/demo/lines/evil");
        let ext = sb2.home().join("external-repo");
        fs::create_dir_all(&ext).unwrap();
        git(&ext, &["init", "-q"]);
        fs::write(ext.join("s.txt"), "secret\n").unwrap();
        git(&ext, &["add", "s.txt"]);
        git(&ext, &["commit", "-qm", "secret"]);
        fs::remove_dir_all(evil.join(".git")).unwrap();
        std::os::unix::fs::symlink(ext.join(".git"), evil.join(".git")).unwrap();
        let err = sb2.layr(layr_bin(), Some(&m2), ["git", "ref", "import", "--line", "evil"]).run().unwrap();
        assert!(!err.success && err.stderr.contains("not a plain directory"), "stderr: {}", err.stderr);

        // 5. Foreign second entry in `objects/info/alternates` is rejected fail-closed.
        let alt = m2.join(".git/objects/info/alternates");
        let orig = fs::read_to_string(&alt).unwrap();
        fs::write(&alt, format!("{orig}{}\n", ext.join(".git/objects").display())).unwrap();
        let alt_err = sb2.layr(layr_bin(), Some(&m2), ["git", "ref", "native", "main"]).run().unwrap();
        assert!(!alt_err.success && alt_err.stderr.contains("not a valid Layr Git mirror"), "stderr: {}", alt_err.stderr);
        fs::write(&alt, &orig).unwrap();

        // 6. Manually moving a sibling branch ref to an unrelated known commit still blocks close.
        sb2.layr(layr_bin(), Some(&m2), ["fork", "sib"]).ok().unwrap();
        sb2.layr(layr_bin(), Some(&m2), ["fork", "other"]).ok().unwrap();
        let other = sb2.home().join("projects/demo/lines/other");
        fs::write(other.join("o.txt"), "o\n").unwrap();
        sb2.layr(layr_bin(), Some(&other), ["snap", "-m", "other commit"]).ok().unwrap();
        let other_oid = sb2.layr(layr_bin(), Some(&other), ["git", "rev-parse", "@"]).ok().unwrap().stdout.trim().to_string();
        sb2.layr(layr_bin(), Some(&m2), ["fork", "victim"]).ok().unwrap();
        let victim = sb2.home().join("projects/demo/lines/victim");
        git(&victim, &["update-ref", "refs/heads/sib", &other_oid]);
        let manual_err = sb2.layr(layr_bin(), Some(&m2), ["close", "victim"]).run().unwrap();
        assert!(!manual_err.success && manual_err.stderr.contains("refs/heads/sib"), "stderr: {}", manual_err.stderr);
    }
}
