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
