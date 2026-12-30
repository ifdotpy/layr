use crate::support::{init_cost_peer_repo, layr_bin};
use layr_testkit::{assert_cost, cost};

#[test]
fn contract() {
    cost::net_contract(|sb| {
        let (_peer, main, remote) = init_cost_peer_repo(sb);
        sb.layr(layr_bin(), Some(&main), ["push", &remote]).ok().unwrap();
        let opened =
            sb.layr(layr_bin(), Some(&main), ["review", "open", "--title", "t", "--json"]).ok().unwrap().json_value().unwrap();
        let id = opened["id"].as_str().unwrap().to_string();
        let note = sb.dir().join("note.txt");
        std::fs::write(&note, "attached-blob-for-net-contract\n").unwrap();
        sb.layr(layr_bin(), Some(&main), ["review", "attach", &id, "--file", note.to_str().unwrap()]).ok().unwrap();
        let (_, c) = sb.layr(layr_bin(), Some(&main), ["push", &remote]).measure().unwrap();
        assert_cost!(c, { NetRequests <= 4, NetObjectsSent == 1, NetBytesSent >= 64 });
    });
}
