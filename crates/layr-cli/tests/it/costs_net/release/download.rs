use crate::support::{layr_bin, make_fake_layr_tar_gz, start_mock_release_server};
use layr_testkit::{assert_cost, cost};

#[test]
fn contract() {
    cost::net_contract(|sb| {
        let srv = start_mock_release_server(make_fake_layr_tar_gz());
        let dst = sb.dir().join("layr-updated");
        let (_, c) = sb
            .layr(layr_bin(), None, ["sys", "update", "--source", &srv.url("/p/layr"), "--target", dst.to_str().unwrap()])
            .measure()
            .unwrap();
        assert_cost!(c, { NetRequests == 2, NetBytesReceived >= 100 });
    });
}
