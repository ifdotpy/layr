use crate::support::{init_cost_repo, layr_bin};
use layr_testkit::{assert_cost, cost};

#[test]
fn contract() {
    cost::contract(|sb| {
        let main = init_cost_repo(sb);
        sb.layr(layr_bin(), Some(&main), ["snap", "--checkpoint", "-m", "cp1"]).ok().unwrap();
        std::fs::write(main.join("a.txt"), "mutated\n").unwrap();
        let (_, c) = sb.layr(layr_bin(), Some(&main), ["checkpoint", "rollback", "1"]).measure().unwrap();
        assert_cost!(c, { ObjectsWritten <= 4, SqlWriteTxns <= 6, DbOpens <= 10 });
    });
}
