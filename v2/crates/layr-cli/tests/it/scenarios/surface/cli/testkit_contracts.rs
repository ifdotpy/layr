use std::fs;

use layr_testkit::api::StatusReport;

use crate::support::{Backend, Template, layr_bin, sandbox_for};

fn run_clean_status_contract(backend: Backend) {
    let sb = sandbox_for("strict-json-status", backend);
    assert_eq!(sb.backend(), backend);
    sb.layr(layr_bin(), None, ["init", "demo"]).ok().unwrap();
    let main_dir = sb.home().join("projects/demo/lines/main");

    // Seed workspace from a disk-cached content template cloned via reflink (non-replacing).
    let seed_dst = sb.dir().join("seed-tree");
    Template::ensure_and_clone("mini-demo-src", 1, "v1", &seed_dst, |dir| {
        fs::write(dir.join("hello.txt"), "hello layr\n")?;
        Ok(())
    })
    .unwrap();
    fs::copy(seed_dst.join("hello.txt"), main_dir.join("hello.txt")).unwrap();
    sb.layr(layr_bin(), Some(&main_dir), ["snap", "-m", "seed"]).ok().unwrap();

    // Canonical DTO roundtrip check against `layr_api::StatusReport`.
    let report: StatusReport = sb
        .layr(layr_bin(), Some(&main_dir), ["status", "--json"])
        .json()
        .unwrap();
    assert_eq!(report.line, "main");
    assert!(report.changes_by_layer.is_empty());
}

layr_testkit::backends!(
    clean_status_strict_json_contract,
    [plain, btrfs, overlayfs, fuse, apfs],
    run_clean_status_contract
);
