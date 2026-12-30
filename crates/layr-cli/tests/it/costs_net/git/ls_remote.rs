use crate::support::{init_cost_origin, init_cost_repo, layr_bin, start_mock_git_http};
use layr_testkit::{assert_cost, cost};

#[test]
fn contract() {
    cost::net_contract(|sb| {
        let main = init_cost_repo(sb);
        let bare = init_cost_origin(sb, &main);
        let srv = start_mock_git_http(bare);
        sb.layr(layr_bin(), Some(&main), ["trust", "remote", "add", "httpgit", &srv.url("/repo.git")]).ok().unwrap();
        std::fs::write(main.join("b.txt"), "branch\n").unwrap();
        sb.layr(layr_bin(), Some(&main), ["snap", "-m", "branch"]).ok().unwrap();
        let (_, c) = sb.layr(layr_bin(), Some(&main), ["push", "httpgit", "--branch", "feat"]).measure().unwrap();
        assert_cost!(c, { NetRequests <= 3, NetBytesSent >= 1, NetBytesSent <= 1_024 });
        assert!(c.net_op_count("git/ls_remote") >= 1);
        assert_eq!(c.net_op_count("git/push"), 1);
    });
}
