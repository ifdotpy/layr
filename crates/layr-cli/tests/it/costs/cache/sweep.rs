use crate::support::{init_cost_repo, layr_bin};
use layr_testkit::{assert_cost, cost};

#[test]
fn contract() {
    cost::contract(|sb| {
        let main = init_cost_repo(sb);
        let orphan = sb.home().join("projects/demo/caches/run-stale");
        std::fs::create_dir_all(&orphan).unwrap();
        std::fs::write(orphan.join("old.bin"), "garbage\n").unwrap();
        let (_, c) = sb.layr(layr_bin(), Some(&main), ["cache", "sweep", "--grace-secs", "0"]).measure().unwrap();
        assert!(!orphan.exists(), "cache sweep must remove orphan run-state dir");
        assert_cost!(c, { FilesHashed == 0, ObjectsWritten == 0, SqlWriteTxns <= 4, DbOpens <= 10 });
    });
}
