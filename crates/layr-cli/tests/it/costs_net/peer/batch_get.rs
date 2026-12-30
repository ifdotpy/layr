use crate::support::{init_cost_peer_repo, layr_bin, seed_peer_commit};
use layr_testkit::{assert_cost, cost};

#[test]
fn contract() {
    cost::net_contract(|sb| {
        let (peer, main, remote) = init_cost_peer_repo(sb);
        sb.layr(layr_bin(), Some(&main), ["push", &remote]).ok().unwrap();
        seed_peer_commit(&peer, &[("a.txt", b"alpha\n"), ("b.txt", b"beta\n")], false, false);
        let (_, c) = sb.layr(layr_bin(), Some(&main), ["pull", &remote]).measure().unwrap();
        assert_cost!(c, { NetRequests <= 4, NetObjectsReceived >= 2, NetBytesReceived >= 64 });
    });
}
