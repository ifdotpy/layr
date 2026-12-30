use crate::support::{init_cost_repo, layr_bin};
use layr_testkit::{assert_cost, cost};

#[test]
fn contract() {
    cost::contract(|sb| {
        let main = init_cost_repo(sb);
        let (out, c) = sb
            .layr(layr_bin(), Some(&main), ["memo", "run", "--name", "m1", "--json", "--", "sh", "-c", "echo memo-ok"])
            .measure()
            .unwrap();
        let val: serde_json::Value = serde_json::from_str(&out.stdout).unwrap();
        assert_eq!(val["hit"].as_bool(), Some(false), "first memo run must record a miss: {val}");
        assert!(!val["attestation_id"].as_str().unwrap_or("").is_empty(), "memo run must persist signed attestation: {val}");
        let hit_out = sb
            .layr(layr_bin(), Some(&main), ["memo", "run", "--name", "m1", "--json", "--", "sh", "-c", "echo memo-ok"])
            .ok()
            .unwrap();
        let hit_val: serde_json::Value = serde_json::from_str(&hit_out.stdout).unwrap();
        assert_eq!(hit_val["hit"].as_bool(), Some(true), "persisted memo attestation must serve second run as HIT: {hit_val}");
        assert_cost!(c, { ObjectsWritten <= 8, SqlWriteTxns <= 8, DbOpens <= 12 });
    });
}
