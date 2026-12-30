use crate::support::{init_cost_peer_repo, layr_bin};
use layr_testkit::{assert_cost, cost};

#[test]
fn contract() {
    cost::net_contract(|sb| {
        let (_peer, main, remote) = init_cost_peer_repo(sb);
        sb.layr(layr_bin(), Some(&main), ["push", &remote]).ok().unwrap();
        let old = sb.layr(layr_bin(), Some(&main), ["git", "rev-parse", "HEAD"]).ok().unwrap().stdout.trim().to_string();
        std::fs::write(main.join("h.txt"), "cas\n").unwrap();
        sb.layr(layr_bin(), Some(&main), ["snap", "-m", "c2"]).ok().unwrap();
        let (_, c) = sb.layr(layr_bin(), Some(&main), ["push", &remote, "--expect", &old]).measure().unwrap();
        assert_cost!(c, { NetRequests <= 6, NetBytesReceived >= 32 });
    });
}
