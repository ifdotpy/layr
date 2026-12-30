use crate::support::layr_bin;
use layr_testkit::{assert_cost, cost};

#[test]
fn contract() {
    cost::contract(|sb| {
        let (_, c) = sb.layr(layr_bin(), None, ["daemon", "status", "--json"]).measure_any().unwrap();
        assert_cost!(c, { FilesHashed == 0, ObjectsWritten == 0, DbOpens == 0, SqlStatements == 0 });
    });
}
