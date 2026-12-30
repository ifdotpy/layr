use crate::support::{init_cost_repo, layr_bin};
use layr_testkit::{assert_cost, cost};

#[test]
fn contract() {
    cost::contract(|sb| {
        let main = init_cost_repo(sb);
        sb.layr(layr_bin(), Some(&main), ["sys", "config", "set", "check.fast", "true"]).ok().unwrap();
        let (_, c) = sb.layr(layr_bin(), Some(&main), ["sys", "config", "get", "check.fast"]).measure().unwrap();
        assert_cost!(c, { FilesHashed == 0, ObjectsWritten == 0, SqlWriteTxns == 0, DbOpens <= 5 });
    });
}
