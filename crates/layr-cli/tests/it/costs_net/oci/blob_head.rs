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
        let target = format!("{}/demo/app:v1", oci.addr);
        // First push uploads config + layer; second push hits stateful HEAD 200 and skips both uploads.
        sb.layr(layr_bin(), Some(&main), ["image", "compose", "--layer", layer.to_str().unwrap(), "--push-oci", &target])
            .ok()
            .unwrap();
        let (_, c) = sb
            .layr(layr_bin(), Some(&main), ["image", "compose", "--layer", layer.to_str().unwrap(), "--push-oci", &target])
            .measure()
            .unwrap();
        assert_cost!(c, { NetRequests == 3, NetBytesSent >= 64, NetBytesSent <= 8_192 });
        assert_eq!(c.net_op_count("oci/blob_head"), 2);
        assert_eq!(c.net_op_count("oci/blob_upload"), 0);
    });
}
