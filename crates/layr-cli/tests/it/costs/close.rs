use crate::support::{init_cost_repo, layr_bin, wait_for_trash_reapers};
use layr_testkit::{assert_cost, cost};

#[test]
fn contract() {
    cost::contract(|sb| {
        let main = init_cost_repo(sb);
        sb.layr(layr_bin(), Some(&main), ["fork", "feat"]).ok().unwrap();
        let (_, c) = sb.layr(layr_bin(), Some(&main), ["close", "feat", "--json"]).measure().unwrap();
        assert_cost!(c, { ObjectsWritten == 0, DbOpens <= 6, SqlWriteTxns <= 2 });
        wait_for_trash_reapers(sb.home());
    });
}
