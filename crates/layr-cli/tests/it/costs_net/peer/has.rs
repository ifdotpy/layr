use crate::support::{init_cost_peer_repo, layr_bin};
use layr_testkit::{assert_cost, cost};

#[test]
fn contract() {
    cost::net_contract(|sb| {
        let (_peer, main, remote) = init_cost_peer_repo(sb);
        sb.layr(layr_bin(), Some(&main), ["push", &remote]).ok().unwrap();
        for i in 0..70 {
            std::fs::write(main.join(format!("m-{i:03}.txt")), format!("val-{i}\n")).unwrap();
        }
        sb.layr(layr_bin(), Some(&main), ["snap", "-m", "many"]).ok().unwrap();
        let (_, c) = sb.layr(layr_bin(), Some(&main), ["push", &remote]).measure().unwrap();
        assert_cost!(c, { NetRequests <= 6, NetObjectsSent >= 70, NetBytesSent >= 512 });
    });
}
