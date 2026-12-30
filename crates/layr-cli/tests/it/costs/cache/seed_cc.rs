use crate::support::{init_cost_repo, layr_bin};
use layr_testkit::{assert_cost, cost};

#[test]
fn contract() {
    cost::contract(|sb| {
        let main = init_cost_repo(sb);
        let out_dir = main.join("build");
        std::fs::create_dir_all(&out_dir).unwrap();
        std::fs::write(out_dir.join("compile_commands.json"), "[]").unwrap();
        let (_, c) = sb.layr(layr_bin(), Some(&main), ["cache", "seed-cc", "--compdb", "build/compile_commands.json"]).measure().unwrap();
        assert_cost!(c, { ObjectsWritten == 0, DbOpens <= 8, SqlWriteTxns == 0 });
    });
}
