use crate::support::{init_cost_repo, layr_bin};
use layr_testkit::{assert_cost, cost};

#[test]
fn contract() {
    cost::contract(|sb| {
        let main = init_cost_repo(sb);
        let layer_dir = sb.dir().join("img-layer");
        std::fs::create_dir_all(&layer_dir).unwrap();
        std::fs::write(layer_dir.join("hello.txt"), "hi\n").unwrap();
        let (_, c) = sb
            .layr(layr_bin(), Some(&main), ["image", "compose", "--layer", layer_dir.to_str().unwrap(), "--json"])
            .measure()
            .unwrap();
        assert_cost!(c, { ObjectsWritten >= 1, SqlWriteTxns <= 4, DbOpens <= 10 });
    });
}
