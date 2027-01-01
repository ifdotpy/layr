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
        // Clear local project & object pool so `new --full` hydrates real Git objects from S3.
        let _ = std::fs::remove_dir_all(sb.home().join("projects/demo"));
        let _ = std::fs::remove_dir_all(sb.home().join("objects"));
        let (_, c) = sb.layr(layr_bin(), None, ["new", &url, "demo", "--full"]).measure().unwrap();
        assert_cost!(c, { NetRequests <= 10, NetObjectsReceived >= 1, NetBytesReceived >= 64, NetBytesReceived <= 65_536 });
        assert!(c.net_op_count("s3/get") >= 2);
    });
}
