use crate::support::{init_cost_repo, layr_bin};
use layr_testkit::{assert_cost, cost};

#[test]
fn contract() {
    cost::contract(|sb| {
        let main = init_cost_repo(sb);
        std::fs::write(main.join("layr.toml"), "[caches.build]\npath = \"out\"\nadapter = \"exec\"\n").unwrap();
        sb.layr(layr_bin(), Some(&main), ["snap", "-m", "add cache"]).ok().unwrap();
        std::fs::create_dir_all(main.join("out")).unwrap();
        std::fs::write(main.join("out/a.bin"), "payload\n").unwrap();
        sb.layr(layr_bin(), Some(&main), ["cache", "save", "build"]).ok().unwrap();
        let (_, c) = sb.layr(layr_bin(), Some(&main), ["cache", "gc", "--json"]).measure().unwrap();
        assert_cost!(c, { FilesHashed == 0, ObjectsWritten == 0, SqlWriteTxns <= 4, DbOpens <= 10 });
    });
}
