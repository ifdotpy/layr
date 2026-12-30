use crate::support::{init_cost_repo, layr_bin};
use layr_testkit::{assert_cost, cost};

#[test]
fn contract() {
    cost::contract(|sb| {
        let main = init_cost_repo(sb);
        let (_, c) = sb.layr(layr_bin(), Some(&main), ["review", "open", "--title", "my change", "--json"]).measure().unwrap();
        assert_cost!(c, { FilesHashed == 0, ObjectsWritten == 0, DbOpens <= 6, SqlWriteTxns <= 3 });
    });
}
