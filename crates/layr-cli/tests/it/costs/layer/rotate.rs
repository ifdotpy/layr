use crate::support::{init_cost_repo, layr_bin};
use layr_testkit::{assert_cost, cost};

#[test]
fn contract() {
    cost::contract(|sb| {
        let main = init_cost_repo(sb);
        sb.layr(layr_bin(), Some(&main), ["layer", "create", "secrets", "--visibility", "private", "--paths", "secrets/**"])
            .ok()
            .unwrap();
        let (_, c) = sb.layr(layr_bin(), Some(&main), ["layer", "rotate", "secrets"]).measure().unwrap();
        assert_cost!(c, { FilesHashed == 0, DbOpens <= 6, SqlWriteTxns <= 3 });
    });
}
