use crate::support::{init_cost_peer_repo, layr_bin};
use layr_testkit::{assert_cost, cost};

#[test]
fn contract() {
    cost::net_contract(|sb| {
        let (peer, main, _remote) = init_cost_peer_repo(sb);
        let (_, c) = sb
            .layr(layr_bin(), Some(&main), ["memo", "run", "--name", "m1", "--remote", &peer.url(), "--", "sh", "-c", "echo ok"])
            .measure()
            .unwrap();
        assert_cost!(c, { NetRequests <= 6, NetObjectsSent >= 1, NetBytesSent >= 64 });
    });
}
