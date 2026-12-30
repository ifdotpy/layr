use crate::support::{init_cost_repo, layr_bin, seed_cost_peer};
use layr_testkit::{assert_cost, cost};

#[test]
fn contract() {
    cost::contract(|sb| {
        let main = init_cost_repo(sb);
        seed_cost_peer(sb, "cost-peer-1");
        let (_, c) = sb.layr(layr_bin(), Some(&main), ["trust", "revoke", "cost-peer-1", "--all"]).measure().unwrap();
        assert_cost!(c, { FilesHashed == 0, ObjectsWritten == 0, SqlWriteTxns >= 1, SqlWriteTxns <= 6, DbOpens <= 14 });
    });
}
