use crate::support::{init_cost_repo, layr_bin};
use layr_testkit::{assert_cost, cost};

#[test]
fn contract() {
    cost::contract(|sb| {
        let main = init_cost_repo(sb);
        std::fs::write(main.join("c.txt"), "new-payload-bytes\n").unwrap();
        let (_, c) = sb.layr(layr_bin(), Some(&main), ["snap", "-m", "add c"]).measure().unwrap();
        assert_cost!(c, {
            ObjectsWritten >= 1,
            ObjectsWritten <= 4,
            ObjectBytesWritten >= 18,
            BytesHashed >= 18,
            DbOpens <= 3,
            SqlWriteTxns <= 3,
        });
        std::fs::write(main.join("c_dup.txt"), "new-payload-bytes\n").unwrap();
        let (_, c_dup) = sb.layr(layr_bin(), Some(&main), ["snap", "-m", "dup"]).measure().unwrap();
        assert_cost!(c_dup, { ObjectsDeduped >= 1, DbOpens <= 3 });
    });
}
