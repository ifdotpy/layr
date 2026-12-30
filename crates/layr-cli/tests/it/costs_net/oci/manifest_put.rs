use crate::support::{init_cost_repo, layr_bin, start_mock_oci};
use layr_testkit::{assert_cost, cost};

#[test]
fn contract() {
    cost::net_contract(|sb| {
        let main = init_cost_repo(sb);
        let oci = start_mock_oci();
        let layer = sb.dir().join("l");
        std::fs::create_dir_all(&layer).unwrap();
        std::fs::write(layer.join("f.txt"), "hi\n").unwrap();
        let (_, c) = sb
            .layr(
                layr_bin(),
                Some(&main),
                ["image", "compose", "--layer", layer.to_str().unwrap(), "--push-oci", &format!("{}/demo/app:v1", oci.addr)],
            )
            .measure()
            .unwrap();
        assert_cost!(c, { NetRequests <= 8, NetBytesSent >= 1 });
    });
}
