use crate::support::{init_cost_repo, layr_bin};
use layr_testkit::{assert_cost, cost};

#[test]
fn contract() {
    cost::contract(|sb| {
        let main = init_cost_repo(sb);
        let (_, c) = sb.layr(layr_bin(), Some(&main), ["memo", "run", "--name", "m1", "--", "true"]).measure().unwrap();
        assert_cost!(c, { ObjectsWritten <= 8, SqlWriteTxns <= 8, DbOpens <= 12 });
    });
}
