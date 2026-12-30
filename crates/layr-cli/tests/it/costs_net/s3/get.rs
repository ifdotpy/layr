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
        let (_, c) = sb.layr(layr_bin(), Some(&main), ["pull", "s3hub"]).measure().unwrap();
        assert_cost!(c, { NetRequests <= 4, NetBytesReceived >= 64 });
    });
}
