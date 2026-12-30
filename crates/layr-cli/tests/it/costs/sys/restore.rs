use crate::support::{init_cost_repo, layr_bin};
use layr_testkit::{assert_cost, cost};

#[test]
fn contract() {
    cost::contract(|sb| {
        let main = init_cost_repo(sb);
        sb.layr(layr_bin(), Some(&main), ["fork", "old"]).ok().unwrap();
        sb.layr(layr_bin(), Some(&main), ["sys", "archive", "old"]).ok().unwrap();
        let (_, c) = sb.layr(layr_bin(), Some(&main), ["sys", "restore", "old"]).measure().unwrap();
        assert_cost!(c, { ObjectsWritten == 0, DbOpens <= 8, SqlWriteTxns <= 4 });
    });
}
