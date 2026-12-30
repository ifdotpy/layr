use crate::support::{init_cost_peer_with_run, layr_bin};
use layr_testkit::{assert_cost, cost};

#[test]
fn contract() {
    cost::net_contract(|sb| {
        let (_peer, main, remote) = init_cost_peer_with_run(sb);
        sb.layr(layr_bin(), Some(&main), ["push", &remote]).ok().unwrap();
        let (_, c) = sb.layr(layr_bin(), Some(&main), ["run", "--on", &remote, "--", "true"]).measure().unwrap();
        assert_cost!(c, { NetRequests <= 4, NetBytesSent >= 32 });
    });
}
