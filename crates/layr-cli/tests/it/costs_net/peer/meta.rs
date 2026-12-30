use crate::support::{init_cost_peer_repo, layr_bin};
use layr_testkit::{assert_cost, cost};

#[test]
fn contract() {
    cost::net_contract(|sb| {
        let (_peer, main, remote) = init_cost_peer_repo(sb);
        sb.layr(layr_bin(), Some(&main), ["push", &remote]).ok().unwrap();
        sb.layr(layr_bin(), Some(&main), ["pull", &remote]).ok().unwrap();
        let (_, c) = sb.layr(layr_bin(), Some(&main), ["pull", &remote]).measure().unwrap();
        assert_cost!(c, { NetRequests == 1, NetBytesSent >= 16, NetBytesReceived == 0 });
    });
}
