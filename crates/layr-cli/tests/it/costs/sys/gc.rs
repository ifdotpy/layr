use crate::support::{init_cost_repo, layr_bin};
use layr_testkit::{assert_cost, cost};

#[test]
fn contract() {
    cost::contract(|sb| {
        let main = init_cost_repo(sb);
        let pool = layr_objects::ObjectPool::open(sb.home().join("objects")).unwrap();
        let orphan = pool.put_blob(b"unreachable-gc-cost-blob").unwrap();
        let (out, c) = sb.layr(layr_bin(), Some(&main), ["sys", "gc", "--grace-secs", "0", "--json"]).measure().unwrap();
        let val: serde_json::Value = serde_json::from_str(&out.stdout).unwrap();
        assert!(val["deleted_objects"].as_u64().unwrap_or(0) >= 1, "sys gc must delete unreferenced blob: {val}");
        assert!(pool.get_blob(&orphan).is_err(), "orphan blob must be swept");
        assert_cost!(c, { FilesHashed == 0, ObjectsWritten == 0, SqlWriteTxns <= 4, DbOpens <= 12 });
    });
}
