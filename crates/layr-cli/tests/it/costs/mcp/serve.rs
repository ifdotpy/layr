use crate::support::{init_cost_repo, layr_bin};
use layr_testkit::{assert_cost, cost};

#[test]
fn contract() {
    cost::contract(|sb| {
        let main = init_cost_repo(sb);
        let req = "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2024-11-05\",\"capabilities\":{},\"clientInfo\":{\"name\":\"cost\",\"version\":\"1\"}}}\n                   {\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/call\",\"params\":{\"name\":\"layr_log\",\"arguments\":{\"limit\":2}}}\n";
        let (out, c) = sb.layr(layr_bin(), Some(&main), ["mcp", "serve"]).stdin(req).measure().unwrap();
        assert_eq!(out.stdout.lines().filter(|l| !l.trim().is_empty()).count(), 2);
        assert_cost!(c, { FilesHashed == 0, ObjectsWritten == 0, SqlWriteTxns == 0, DbOpens <= 10 });
    });
}
