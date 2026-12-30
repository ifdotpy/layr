use crate::support::{init_cost_origin, init_cost_repo, layr_bin};
use layr_testkit::{assert_cost, cost};

#[test]
fn contract() {
    cost::contract(|sb| {
        let main = init_cost_repo(sb);
        let _bare = init_cost_origin(sb, &main);
        let (_, c) = sb.layr(layr_bin(), Some(&main), ["pull", "origin", "--fetch-only"]).measure().unwrap();
        assert_cost!(c, { FilesHashed == 0, DbOpens <= 8, SqlWriteTxns <= 4 });
    });
}
