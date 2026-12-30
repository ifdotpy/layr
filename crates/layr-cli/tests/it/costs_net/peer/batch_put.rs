use crate::support::{init_cost_peer_repo, layr_bin};
use layr_testkit::{assert_cost, cost};

#[test]
fn contract() {
    cost::net_contract(|sb| {
        let (_peer, main, remote) = init_cost_peer_repo(sb);
        sb.layr(layr_bin(), Some(&main), ["push", &remote]).ok().unwrap();
        std::fs::write(main.join("f1.txt"), "one\n").unwrap();
        std::fs::write(main.join("f2.txt"), "two\n").unwrap();
        sb.layr(layr_bin(), Some(&main), ["snap", "-m", "two"]).ok().unwrap();
        let (_, c) = sb.layr(layr_bin(), Some(&main), ["push", &remote]).measure().unwrap();
        assert_cost!(c, { NetRequests <= 4, NetObjectsSent >= 2, NetBytesSent >= 64 });
    });
}
