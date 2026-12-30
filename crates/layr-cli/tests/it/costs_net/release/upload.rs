use crate::support::{layr_bin, make_fake_layr_tar_gz, start_mock_release_server};
use layr_testkit::{assert_cost, cost};

#[test]
fn contract() {
    cost::net_contract(|sb| {
        let srv = start_mock_release_server(make_fake_layr_tar_gz());
        let art = sb.dir().join("demo.bin");
        std::fs::write(&art, b"release-artifact").unwrap();
        let (_, c) = sb
            .layr(
                layr_bin(),
                None,
                ["release", "v0.1.0", "--no-local", "--public-url", &srv.url("/p/layr"), art.to_str().unwrap()],
            )
            .measure()
            .unwrap();
        assert_cost!(c, { NetRequests == 2, NetBytesSent >= 32 });
    });
}
