use crate::support::layr_bin;
use layr_testkit::{assert_cost, cost};

#[test]
fn contract() {
    cost::contract(|sb| {
        let src = sb.dir().join("seed-git");
        std::fs::create_dir_all(&src).unwrap();
        sb.cmd("git", Some(&src), ["init", "-b", "main"]).ok().unwrap();
        sb.cmd("git", Some(&src), ["config", "user.name", "Test"]).ok().unwrap();
        sb.cmd("git", Some(&src), ["config", "user.email", "t@e"]).ok().unwrap();
        for i in 0..100 {
            std::fs::write(src.join(format!("f{i}.txt")), format!("hello {i}\n")).unwrap();
        }
        sb.cmd("git", Some(&src), ["add", "."]).ok().unwrap();
        sb.cmd("git", Some(&src), ["commit", "-m", "init"]).ok().unwrap();
        sb.cmd("git", Some(&src), ["gc", "-q"]).ok().unwrap();
        let (_, c) = sb.layr(layr_bin(), None, ["new", "--from-git", &src.to_string_lossy(), "demo"]).measure().unwrap();
        assert_cost!(c, { DbOpens <= 8, GitPacksWritten == 1, GitObjectsPacked >= 100, ObjectsWritten == 0 });
    });
}
