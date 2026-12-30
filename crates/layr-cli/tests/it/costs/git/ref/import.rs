use crate::support::{init_cost_repo, layr_bin};
use layr_testkit::{assert_cost, cost};

#[test]
fn contract() {
    cost::contract(|sb| {
        let main = init_cost_repo(sb);
        sb.cmd("git", Some(&main), ["branch", "ext-branch"]).ok().unwrap();
        let (_, c) = sb.layr(layr_bin(), Some(&main), ["git", "ref", "import"]).measure().unwrap();
        assert_cost!(c, { FilesHashed == 0, ObjectsWritten == 0, SqlWriteTxns <= 4, DbOpens <= 8 });
    });
}
