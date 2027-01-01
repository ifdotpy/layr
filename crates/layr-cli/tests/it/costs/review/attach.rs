use crate::support::{init_cost_repo, layr_bin};
use layr_testkit::{assert_cost, cost};

#[test]
fn contract() {
    cost::contract(|sb| {
        let main = init_cost_repo(sb);
        let opened =
            sb.layr(layr_bin(), Some(&main), ["review", "open", "--title", "t", "--json"]).ok().unwrap().json_value().unwrap();
        let id = opened["id"].as_str().unwrap().to_string();
        let note = sb.dir().join("note.txt");
        std::fs::write(&note, "attached-note\n").unwrap();
        let (_, c) =
            sb.layr(layr_bin(), Some(&main), ["review", "attach", &id, "--file", &note.to_string_lossy()]).measure().unwrap();
        assert_cost!(c, { FilesHashed == 0, ObjectsWritten >= 1, DbOpens <= 3, SqlWriteTxns <= 2 });
    });
}
