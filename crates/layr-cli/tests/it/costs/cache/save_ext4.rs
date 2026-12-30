use crate::support::{init_cost_repo, layr_bin};
use layr_testkit::{assert_cost, cost};

#[test]
fn contract() {
    cost::contract(|sb| {
        let main = init_cost_repo(sb);
        let img = sb.dir().join("sample.ext4");
        std::fs::write(&img, vec![0x5au8; 4096]).unwrap();
        let (_, c) = sb
            .layr(
                layr_bin(),
                Some(&main),
                ["cache", "save-ext4", "pgdata", img.to_str().unwrap(), "--workspace", main.to_str().unwrap()],
            )
            .measure()
            .unwrap();
        assert_cost!(c, { ObjectsWritten >= 1, ObjectBytesWritten >= 100, DbOpens <= 10, SqlWriteTxns <= 4 });
    });
}
