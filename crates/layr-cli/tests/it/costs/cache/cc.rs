use crate::support::{init_cost_repo, layr_bin};
use layr_testkit::{assert_cost, cost};

#[test]
fn contract() {
    cost::contract(|sb| {
        let main = init_cost_repo(sb);
        let cc = ["/usr/bin/clang", "/usr/bin/cc", "/usr/bin/gcc"]
            .into_iter()
            .find(|p| std::path::Path::new(p).is_file())
            .expect("C compiler available");
        std::fs::write(main.join("unit.c"), "int f(void) { return 7; }\n").unwrap();
        let (_, c_miss) =
            sb.layr(layr_bin(), Some(&main), ["cache", "cc", "--", cc, "-c", "unit.c", "-o", "unit.o"]).measure().unwrap();
        assert_cost!(c_miss, { ActionMisses == 1, ActionHits == 0, DbOpens <= 8 });
        std::fs::remove_file(main.join("unit.o")).unwrap();
        let (_, c_hit) =
            sb.layr(layr_bin(), Some(&main), ["cache", "cc", "--", cc, "-c", "unit.c", "-o", "unit.o"]).measure().unwrap();
        assert_cost!(c_hit, { ActionHits == 1, ActionMisses == 0, ObjectsWritten == 0, DbOpens <= 8 });
        let (_, c_pt) = sb.layr(layr_bin(), Some(&main), ["cache", "cc", "--", cc, "--version"]).measure().unwrap();
        assert_cost!(c_pt, { ActionPassthroughs == 1, ObjectsWritten == 0, DbOpens <= 8 });
    });
}
