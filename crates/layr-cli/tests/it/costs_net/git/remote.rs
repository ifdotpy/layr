use crate::support::{init_cost_origin, init_cost_repo, layr_bin, start_mock_git_http};
use layr_testkit::{assert_cost, cost};

#[test]
fn contract() {
    cost::net_contract(|sb| {
        let main = init_cost_repo(sb);
        let bare = init_cost_origin(sb, &main);
        sb.cmd("git", Some(&bare), ["update-server-info"]).ok().unwrap();
        let srv = start_mock_git_http(bare);
        sb.layr(layr_bin(), Some(&main), ["trust", "remote", "add", "httpgit", &srv.url("/repo.git")]).ok().unwrap();
        let (_, c) = sb.layr(layr_bin(), Some(&main), ["pull", "httpgit", "--fetch-only"]).measure().unwrap();
        assert_cost!(c, { NetRequests >= 1, NetBytesSent >= 1 });
    });
}
