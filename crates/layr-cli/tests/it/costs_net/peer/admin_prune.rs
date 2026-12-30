use crate::support::{init_cost_peer_repo, layr_bin};
use layr_testkit::{assert_cost, cost};

#[test]
fn contract() {
    cost::net_contract(|sb| {
        let (peer, main, remote) = init_cost_peer_repo(sb);
        sb.layr(layr_bin(), Some(&main), ["push", &remote]).ok().unwrap();
        let (_, c) = sb.layr(layr_bin(), Some(&main), ["peer", "prune", "demo", "--peer", &peer.url()]).measure().unwrap();
        assert_cost!(c, { NetRequests == 1, NetBytesReceived >= 16 });
    });
}
