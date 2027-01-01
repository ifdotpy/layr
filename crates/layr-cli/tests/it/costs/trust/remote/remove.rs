use crate::support::{init_cost_repo, layr_bin};
use layr_testkit::{assert_cost, cost};

#[test]
fn contract() {
    cost::contract(|sb| {
        let main = init_cost_repo(sb);
        sb.layr(layr_bin(), Some(&main), ["trust", "remote", "add", "r1", "peer://127.0.0.1:7420"]).ok().unwrap();
        let (_, c) = sb.layr(layr_bin(), Some(&main), ["trust", "remote", "remove", "r1"]).measure().unwrap();
        assert_cost!(c, { FilesHashed == 0, ObjectsWritten == 0, DbOpens <= 2 });
    });
}
