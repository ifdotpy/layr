use crate::support::{init_cost_repo, layr_bin};
use layr_testkit::{assert_cost, cost};

#[test]
fn contract() {
    cost::contract(|sb| {
        let main = init_cost_repo(sb);
        std::fs::write(main.join("layr.toml"), "[caches.build]\npath = \"out\"\nadapter = \"exec\"\n").unwrap();
        sb.layr(layr_bin(), Some(&main), ["snap", "-m", "add cache decl"]).ok().unwrap();
        std::fs::create_dir_all(main.join("out")).unwrap();
        std::fs::write(main.join("out/artifact.bin"), "cached-bytes\n").unwrap();
        let (_, c) = sb.layr(layr_bin(), Some(&main), ["cache", "save", "build"]).measure().unwrap();
        assert_cost!(c, { ObjectsWritten >= 1, ObjectBytesWritten >= 13, DbOpens <= 10, SqlWriteTxns <= 4 });
    });
}
