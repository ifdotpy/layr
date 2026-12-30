use crate::support::{init_cost_peer_repo, layr_bin};
use layr_testkit::{assert_cost, cost};

#[test]
fn contract() {
    cost::net_contract(|sb| {
        let (peer, main, _remote) = init_cost_peer_repo(sb);
        // Warm the peer action cache first, then clear local memo cache so the measured run is a real remote HIT.
        sb.layr(layr_bin(), Some(&main), ["memo", "run", "--name", "m1", "--remote", &peer.url(), "--", "sh", "-c", "echo ok"])
            .ok()
            .unwrap();
        let _ = std::fs::remove_dir_all(sb.home().join("memo_cache"));
        let (_, c) = sb
            .layr(layr_bin(), Some(&main), ["memo", "run", "--name", "m1", "--remote", &peer.url(), "--", "sh", "-c", "echo ok"])
            .measure()
            .unwrap();
        assert_cost!(c, { NetRequests <= 2, NetObjectsReceived >= 2, NetBytesReceived >= 64, NetBytesReceived <= 32_768 });
        assert_eq!(c.net_op_count("peer/action_get"), 2);
    });
}
