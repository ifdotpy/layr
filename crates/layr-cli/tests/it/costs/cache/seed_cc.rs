use crate::support::{init_cost_repo, layr_bin};
use layr_testkit::{assert_cost, cost};

#[test]
fn contract() {
    cost::contract(|sb| {
        let main = init_cost_repo(sb);
        let out_dir = main.join("build");
        std::fs::create_dir_all(&out_dir).unwrap();
        std::fs::write(out_dir.join("unit.c"), "int layr_seed_cost(void) { return 7; }\n").unwrap();
        let cc = ["clang", "cc"]
            .into_iter()
            .find(|c| std::process::Command::new(c).arg("--version").output().is_ok_and(|o| o.status.success()));
        if let Some(compiler) = cc {
            sb.cmd(compiler, Some(&out_dir), ["-MMD", "-MF", "unit.o.d", "-c", "unit.c", "-o", "unit.o"]).ok().unwrap();
            let compdb = serde_json::json!([{
                "directory": out_dir.to_string_lossy(),
                "command": format!("{compiler} -MMD -MF unit.o.d -c unit.c -o unit.o"),
                "file": "unit.c",
                "output": "unit.o"
            }]);
            std::fs::write(out_dir.join("compile_commands.json"), compdb.to_string()).unwrap();
            let (_, c) = sb
                .layr(layr_bin(), Some(&main), ["cache", "seed-cc", "--compdb", "build/compile_commands.json", "-j", "1"])
                .measure()
                .unwrap();
            assert_cost!(c, { ObjectsWritten >= 1, DbOpens <= 10, SqlWriteTxns <= 4 });
        } else {
            std::fs::write(out_dir.join("compile_commands.json"), "[]").unwrap();
            let (_, c) = sb
                .layr(layr_bin(), Some(&main), ["cache", "seed-cc", "--compdb", "build/compile_commands.json"])
                .measure()
                .unwrap();
            assert_cost!(c, { ObjectsWritten == 0, DbOpens <= 8, SqlWriteTxns == 0 });
        }
    });
}
