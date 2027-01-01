use crate::support::{init_cost_repo, layr_bin};
use layr_testkit::{assert_cost, cost};

#[test]
fn contract() {
    cost::contract(|sb| {
        let main = init_cost_repo(sb);
        sb.layr(layr_bin(), Some(&main), ["fork", "topic"]).ok().unwrap();
        let topic = sb.home().join("projects/demo/lines/topic");
        std::fs::write(main.join("m.txt"), "main\n").unwrap();
        sb.layr(layr_bin(), Some(&main), ["snap", "-m", "main move"]).ok().unwrap();
        std::fs::write(topic.join("t.txt"), "topic\n").unwrap();
        sb.layr(layr_bin(), Some(&topic), ["snap", "-m", "topic move"]).ok().unwrap();
        let (_, c) = sb.layr(layr_bin(), Some(&topic), ["git", "rebase", "main"]).measure().unwrap();
        assert_cost!(c, { DbOpens <= 3, SqlWriteTxns <= 4 });
    });
}
