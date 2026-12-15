use std::fs;
use std::process::Command;
use crate::support::{assert_ok, run_layr, tmp_dir};

#[test]
fn e2e_git_backed_access_layers_cli_roundtrip_and_partial_clone() {
    let home_owner = tmp_dir("adr0009-owner");
    let home_full = tmp_dir("adr0009-full");
    let home_partial = tmp_dir("adr0009-partial");
    let bare_main = tmp_dir("adr0009-bare-main");
    let bare_internal = tmp_dir("adr0009-bare-internal");
    let bare_acme = tmp_dir("adr0009-bare-acme");

    for b in [&bare_main, &bare_internal, &bare_acme] {
        assert!(Command::new("git")
            .args(["init", "--bare", b.to_str().unwrap()])
            .status()
            .unwrap()
            .success());
    }

    // 1. Owner initializes project and declares project-local remote + 2 Git-backed access layers
    assert_ok(&run_layr(&home_owner, None, &["init", "suite"]), "init suite");
    let owner_main = home_owner.join("projects/suite/lines/main");

    assert_ok(
        &run_layr(
            &home_owner,
            Some(&owner_main),
            &["remote", "add", "--local", "origin", bare_main.to_str().unwrap()],
        ),
        "remote add --local origin",
    );
    let rlist = assert_ok(&run_layr(&home_owner, Some(&owner_main), &["remote", "list"]), "remote list");
    assert!(rlist.contains("[project]"), "expected project-scoped remote: {rlist}");

    assert_ok(
        &run_layr(
            &home_owner,
            Some(&owner_main),
            &[
                "layer",
                "create",
                "internal",
                "--paths",
                "internal/**",
                "--remote",
                bare_internal.to_str().unwrap(),
            ],
        ),
        "layer create internal",
    );
    assert_ok(
        &run_layr(
            &home_owner,
            Some(&owner_main),
            &[
                "layer",
                "create",
                "client-acme",
                "--paths",
                "clients/acme/**",
                "--remote",
                bare_acme.to_str().unwrap(),
            ],
        ),
        "layer create client-acme",
    );

    let llist = assert_ok(&run_layr(&home_owner, Some(&owner_main), &["layer", "list"]), "layer list");
    assert!(llist.contains("internal") && llist.contains("git"), "expected git layer in list: {llist}");
    assert!(llist.contains("client-acme"), "expected client-acme layer in list: {llist}");

    // 2. Write files across all 3 access boundaries
    fs::write(owner_main.join("README.md"), "# Suite Core\n").unwrap();
    fs::create_dir_all(owner_main.join("internal")).unwrap();
    fs::write(owner_main.join("internal/secret-algo.rs"), "pub fn alpha() -> u32 { 42 }\n").unwrap();
    fs::create_dir_all(owner_main.join("clients/acme")).unwrap();
    fs::write(owner_main.join("clients/acme/theme.css"), "body { color: navy; }\n").unwrap();

    // Mixed commit across layers MUST fail (commit-message leak guard!)
    let mixed = run_layr(&home_owner, Some(&owner_main), &["commit", "-m", "oops mixed"]);
    assert!(!mixed.status.success(), "mixed commit across distinct access layers must be refused");

    assert_ok(
        &run_layr(&home_owner, Some(&owner_main), &["commit", "--layer", "main", "-m", "init core"]),
        "commit main",
    );
    assert_ok(
        &run_layr(
            &home_owner,
            Some(&owner_main),
            &["commit", "--layer", "internal", "-m", "init internal"],
        ),
        "commit internal",
    );
    assert_ok(
        &run_layr(
            &home_owner,
            Some(&owner_main),
            &["commit", "--layer", "client-acme", "-m", "init acme"],
        ),
        "commit acme",
    );

    // 3. Single `layr push` pushes `main` to origin AND each git-backed upper layer to its own repo!
    let push_out = assert_ok(&run_layr(&home_owner, Some(&owner_main), &["push"]), "push all layers");
    assert!(push_out.contains("git layers pushed"), "expected git layers pushed summary: {push_out}");

    // 4. Full-access developer clones `bare_main` -> automatically mounts main + internal + client-acme!
    let clone_full = assert_ok(
        &run_layr(&home_full, None, &["clone", bare_main.to_str().unwrap(), "suite"]),
        "full clone",
    );
    assert!(clone_full.contains("git layers mounted"), "expected mounted git layers: {clone_full}");
    let full_main = home_full.join("projects/suite/lines/main");
    assert_eq!(fs::read_to_string(full_main.join("README.md")).unwrap(), "# Suite Core\n");
    assert_eq!(
        fs::read_to_string(full_main.join("internal/secret-algo.rs")).unwrap(),
        "pub fn alpha() -> u32 { 42 }\n"
    );
    assert_eq!(
        fs::read_to_string(full_main.join("clients/acme/theme.css")).unwrap(),
        "body { color: navy; }\n"
    );

    // 5. Partial-access client/agent clones when `bare_internal` is unreachable/unauthorized ->
    //    MUST succeed gracefully and materialize ONLY main + client-acme!
    fs::remove_dir_all(&bare_internal).unwrap();
    let clone_partial = assert_ok(
        &run_layr(&home_partial, None, &["clone", bare_main.to_str().unwrap(), "suite"]),
        "partial clone",
    );
    assert!(
        clone_partial.contains("skipped unauthorized git layer 'internal'"),
        "expected skipped unauthorized notice: {clone_partial}"
    );
    let partial_main = home_partial.join("projects/suite/lines/main");
    assert_eq!(fs::read_to_string(partial_main.join("README.md")).unwrap(), "# Suite Core\n");
    assert_eq!(
        fs::read_to_string(partial_main.join("clients/acme/theme.css")).unwrap(),
        "body { color: navy; }\n"
    );
    assert!(
        !partial_main.join("internal/secret-algo.rs").exists(),
        "unauthorized internal layer must NOT be materialized on partial clone"
    );

    let _ = fs::remove_dir_all(&home_owner);
    let _ = fs::remove_dir_all(&home_full);
    let _ = fs::remove_dir_all(&home_partial);
    let _ = fs::remove_dir_all(&bare_main);
    let _ = fs::remove_dir_all(&bare_acme);
}
