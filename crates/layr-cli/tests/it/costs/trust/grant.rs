use crate::support::{init_cost_repo, layr_bin, seed_cost_peer};
use layr_testkit::{assert_cost, cost};

#[test]
fn contract() {
    cost::contract(|sb| {
        let main = init_cost_repo(sb);
        seed_cost_peer(sb, "peer-cost-grant");
        let (_, c) = sb.layr(layr_bin(), Some(&main), ["trust", "grant", "peer-cost-grant", "read,write"]).measure().unwrap();
        assert_cost!(c, { FilesHashed == 0, DbOpens <= 6, SqlWriteTxns <= 4 });
    });
}
