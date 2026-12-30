use crate::support::{CostPeer, init_cost_repo, layr_bin};
use layr_testkit::{assert_cost, cost};

#[test]
fn contract() {
    cost::net_contract(|sb| {
        let main = init_cost_repo(sb);
        let peer = CostPeer::start(sb);
        let (_, c) = sb.layr(layr_bin(), Some(&main), ["trust", "join", &peer.addr, &peer.code]).measure().unwrap();
        assert_cost!(c, { NetRequests == 1, NetBytesSent >= 32, NetBytesReceived >= 32 });
    });
}
