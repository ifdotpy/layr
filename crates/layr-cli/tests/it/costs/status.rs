use crate::support::{init_cost_repo, layr_bin};
use layr_testkit::{assert_cost, cost};

#[test]
fn contract() {
    cost::contract(|sb| {
        let main = init_cost_repo(sb);
        sb.layr(layr_bin(), Some(&main), ["status", "--json"]).ok().unwrap();
        let (_, c) = sb.layr(layr_bin(), Some(&main), ["status", "--json"]).measure().unwrap();
        assert_cost!(c, { ObjectsWritten == 0, FilesStat <= 10, DbOpens <= 6, SqlWriteTxns <= 1 });
    });
}
