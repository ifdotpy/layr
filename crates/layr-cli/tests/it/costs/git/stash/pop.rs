use crate::support::{init_cost_repo, layr_bin};
use layr_testkit::{assert_cost, cost};

#[test]
fn contract() {
    cost::contract(|sb| {
        let main = init_cost_repo(sb);
        std::fs::write(main.join("wip.txt"), "wip\n").unwrap();
        sb.layr(layr_bin(), Some(&main), ["git", "stash", "push", "-m", "wip"]).ok().unwrap();
        let (_, c) = sb.layr(layr_bin(), Some(&main), ["git", "stash", "pop"]).measure().unwrap();
        assert_cost!(c, { DbOpens <= 3, SqlWriteTxns <= 3 });
    });
}
