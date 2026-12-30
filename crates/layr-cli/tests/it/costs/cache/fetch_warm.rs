use crate::support::{init_cost_peer_repo, layr_bin};
use layr_testkit::{assert_cost, cost};

#[test]
fn contract() {
    cost::contract(|sb| {
        let (peer, main, remote) = init_cost_peer_repo(sb);
        sb.layr(layr_bin(), Some(&main), ["push", &remote]).ok().unwrap();
        let (_, c) = sb
            .layr(
                layr_bin(),
                Some(&main),
                [
                    "cache",
                    "fetch-warm",
                    "out",
                    "--remote",
                    &peer.url(),
                    "--workspace",
                    main.to_str().unwrap(),
                    "--cache-path",
                    "out",
                    "--adapter",
                    "exec",
                ],
            )
            .measure()
            .unwrap();
        assert_cost!(c, { NetRequests == 1, NetBytesReceived >= 32 });
    });
}
