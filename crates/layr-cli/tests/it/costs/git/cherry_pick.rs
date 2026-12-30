use crate::support::{init_cost_repo, layr_bin};
use layr_testkit::{assert_cost, cost};

#[test]
fn contract() {
    cost::contract(|sb| {
        let main = init_cost_repo(sb);
        sb.layr(layr_bin(), Some(&main), ["fork", "topic"]).ok().unwrap();
        let topic = sb.home().join("projects/demo/lines/topic");
        std::fs::write(topic.join("cp.txt"), "cherry\n").unwrap();
        sb.layr(layr_bin(), Some(&topic), ["snap", "-m", "topic commit"]).ok().unwrap();
        let oid = sb.layr(layr_bin(), Some(&topic), ["git", "rev-parse", "@"]).ok().unwrap().stdout.trim().to_string();
        let (_, c) = sb.layr(layr_bin(), Some(&main), ["git", "cherry-pick", &oid]).measure().unwrap();
        assert_cost!(c, { DbOpens <= 8, SqlWriteTxns <= 4 });
    });
}
