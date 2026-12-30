use crate::support::{init_cost_repo, layr_bin, seed_cost_peer};
use layr_testkit::{assert_cost, cost};

#[test]
fn contract() {
    cost::contract(|sb| {
        let main = init_cost_repo(sb);
        seed_cost_peer(sb, "cost-peer-1");
        let (out, c) = sb.layr(layr_bin(), Some(&main), ["trust", "revoke", "cost-peer-1", "--all", "--json"]).measure().unwrap();
        let val: serde_json::Value = serde_json::from_str(&out.stdout).unwrap();
        assert_eq!(val["revoked"].as_bool(), Some(true), "trust revoke must delete seeded peer: {val}");
        for db_path in [sb.home().join("peers.sqlite"), sb.home().join("projects/demo/meta.sqlite")] {
            let db = layr_core::ProjectDb::open_existing(&db_path).unwrap();
            let count: i64 = db
                .read(|conn| Ok(conn.query_row("SELECT COUNT(*) FROM peers WHERE peer_id = 'cost-peer-1'", [], |r| r.get(0))?))
                .unwrap();
            assert_eq!(count, 0, "revoked peer row must be deleted from {}", db_path.display());
        }
        assert_cost!(c, { FilesHashed == 0, ObjectsWritten == 0, SqlWriteTxns >= 1, SqlWriteTxns <= 6, DbOpens <= 14 });
    });
}
