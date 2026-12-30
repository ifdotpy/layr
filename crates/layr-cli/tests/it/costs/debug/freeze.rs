use crate::support::{init_cost_repo, layr_bin};
use layr_testkit::{assert_cost, cost};

#[test]
fn contract() {
    cost::contract(|sb| {
        let main = init_cost_repo(sb);
        let target = sb.dir().join("freeze-src");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join("state.txt"), "ok\n").unwrap();
        let (_, c) =
            sb.layr(layr_bin(), Some(&main), ["debug", "freeze", "--dir", target.to_str().unwrap(), "--json"]).measure().unwrap();
        assert_cost!(c, { ObjectsWritten <= 8, SqlWriteTxns <= 4, DbOpens <= 10 });
    });
}
