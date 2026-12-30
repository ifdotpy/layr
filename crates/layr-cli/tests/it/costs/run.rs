use crate::support::{init_cost_repo, layr_bin};
use layr_testkit::{assert_cost, cost};

#[test]
fn contract() {
    cost::contract(|sb| {
        let main = init_cost_repo(sb);
        let (_, c) = sb.layr(layr_bin(), Some(&main), ["run", "--", "true"]).measure().unwrap();
        assert_cost!(c, { DbOpens <= 10, SqlWriteTxns <= 6 });
    });
}
