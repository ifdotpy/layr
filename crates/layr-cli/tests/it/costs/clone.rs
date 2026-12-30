use crate::support::layr_bin;
use layr_testkit::{assert_cost, cost};

#[test]
fn contract() {
    cost::contract(|sb| {
        let src = sb.dir().join("seed-clone-git");
        std::fs::create_dir_all(&src).unwrap();
        sb.cmd("git", Some(&src), ["init", "-b", "main"]).ok().unwrap();
        sb.cmd("git", Some(&src), ["config", "user.name", "Test"]).ok().unwrap();
        sb.cmd("git", Some(&src), ["config", "user.email", "t@e"]).ok().unwrap();
        std::fs::write(src.join("a.txt"), "hello\n").unwrap();
        sb.cmd("git", Some(&src), ["add", "."]).ok().unwrap();
        sb.cmd("git", Some(&src), ["commit", "-m", "init"]).ok().unwrap();
        let url = format!("file://{}", src.display());
        let (_, c) = sb.layr(layr_bin(), None, ["clone", &url, "demo-clone"]).measure().unwrap();
        assert_cost!(c, { DbOpens <= 12, SqlWriteTxns <= 10 });
    });
}
