use crate::support::{init_cost_peer_repo, layr_bin};
use layr_testkit::{assert_cost, cost};

#[test]
fn contract() {
    cost::net_contract(|sb| {
        let (peer, main, remote) = init_cost_peer_repo(sb);
        sb.layr(layr_bin(), Some(&main), ["push", &remote]).ok().unwrap();
        std::fs::write(main.join("f1.txt"), "one\n").unwrap();
        std::fs::write(main.join("f2.txt"), "two\n").unwrap();
        sb.layr(layr_bin(), Some(&main), ["snap", "-m", "two"]).ok().unwrap();
        // Pair defaults to `caches = auto`; switch to `on-demand` so small 2-file delta push exercises the <=3 RTT /has bypass.
        sb.layr(layr_bin(), Some(&main), ["trust", "remote", "add", "--local", &remote, &peer.url(), "--caches", "on-demand"])
            .ok()
            .unwrap();
        let (_, c) = sb.layr(layr_bin(), Some(&main), ["push", &remote]).measure().unwrap();
        assert_cost!(c, { NetRequests <= 3, NetObjectsSent >= 2, NetBytesSent >= 64, NetBytesSent <= 32_768 });
        assert_eq!(c.net_op_count("peer/batch_put"), 1);
        assert_eq!(c.net_op_count("peer/has"), 0);
    });
}
