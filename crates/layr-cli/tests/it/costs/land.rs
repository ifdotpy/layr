use crate::support::{init_cost_repo, layr_bin};
use layr_testkit::{assert_cost, cost};

#[test]
fn contract() {
    cost::contract(|sb| {
        let main = init_cost_repo(sb);
        sb.layr(layr_bin(), Some(&main), ["fork", "feat"]).ok().unwrap();
        let feat = sb.home().join("projects/demo/lines/feat");
        std::fs::write(feat.join("feat.txt"), "feature\n").unwrap();
        sb.layr(layr_bin(), Some(&feat), ["snap", "-m", "feat work"]).ok().unwrap();
        let (_, c) = sb.layr(layr_bin(), Some(&feat), ["land"]).measure().unwrap();
        assert_cost!(c, { DbOpens <= 10, SqlWriteTxns <= 6 });
    });
}
