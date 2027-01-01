use crate::support::{init_cost_repo, layr_bin};
use layr_testkit::{assert_cost, cost};

#[test]
fn contract() {
    cost::contract(|sb| {
        let main = init_cost_repo(sb);
        std::fs::write(main.join("undo_me.txt"), "revert this\n").unwrap();
        sb.layr(layr_bin(), Some(&main), ["snap", "-m", "edit to undo"]).ok().unwrap();
        let (_, c) = sb.layr(layr_bin(), Some(&main), ["undo"]).measure().unwrap();
        assert_cost!(c, { SqlWriteTxns <= 3, DbOpens <= 3 });
    });
}
