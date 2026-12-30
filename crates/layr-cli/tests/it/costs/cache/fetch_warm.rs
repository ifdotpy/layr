use crate::support::{init_cost_peer_repo, layr_bin};
use layr_testkit::{assert_cost, cost};

#[test]
fn contract() {
    cost::contract(|sb| {
        let (peer, main, remote) = init_cost_peer_repo(sb);
        // Declare and seed a real build cache entry, push it to the peer, then warm a fresh Git checkout.
        std::fs::write(main.join("layr.toml"), "[caches.out]\npath = \"out\"\nadapter = \"exec\"\n").unwrap();
        sb.layr(layr_bin(), Some(&main), ["snap", "-m", "add-cache"]).ok().unwrap();
        std::fs::create_dir_all(main.join("out")).unwrap();
        std::fs::write(main.join("out/artifact.bin"), "warm-cache-payload\n").unwrap();
        sb.layr(layr_bin(), Some(&main), ["cache", "save", "out"]).ok().unwrap();
        sb.layr(layr_bin(), Some(&main), ["push", &remote, "--caches"]).ok().unwrap();
        let ext = sb.dir().join("ext-warm-ws");
        sb.cmd("git", None, ["clone", main.to_str().unwrap(), ext.to_str().unwrap()]).ok().unwrap();
        // Clear local blob pool (keeping objects/git for git rev-list) so `fetch-warm` fetches cache frames from peer.
        let _ = std::fs::remove_dir_all(sb.home().join("objects/blobs"));
        let _ = std::fs::remove_dir_all(sb.home().join("objects/packs"));
        let (out, c) = sb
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
                    ext.to_str().unwrap(),
                    "--cache-path",
                    "out",
                    "--adapter",
                    "exec",
                    "--json",
                ],
            )
            .measure()
            .unwrap();
        let v = out.json_value().unwrap();
        assert_eq!(v["warm_hit"], true, "expected warm_hit=true: {v}");
        assert!(ext.join("out/artifact.bin").is_file());
        assert_cost!(c, { NetRequests <= 4, NetObjectsReceived >= 2, NetBytesReceived >= 64 });
    });
}
