use crate::support::{init_cost_repo, layr_bin, start_mock_s3};
use layr_testkit::{assert_cost, cost};

#[test]
fn contract() {
    cost::net_contract(|sb| {
        let main = init_cost_repo(sb);
        let s3 = start_mock_s3();
        let url = format!("s3://b/p?endpoint={}", s3.url(""));
        sb.layr(layr_bin(), Some(&main), ["trust", "remote", "add", "s3hub", &url]).ok().unwrap();
        sb.layr(layr_bin(), Some(&main), ["push", "s3hub"]).ok().unwrap();
        // Second push of identical state exercises HEAD 200 skip-upload path (0 objects uploaded).
        let (_, c) = sb.layr(layr_bin(), Some(&main), ["push", "s3hub"]).measure().unwrap();
        assert_cost!(c, { NetRequests <= 10, NetObjectsSent == 0, NetBytesSent >= 32, NetBytesSent <= 16_384 });
        assert!(c.net_op_count("s3/head") >= 1);
        assert_eq!(c.net_op_count("s3/get"), 1);
    });
}
