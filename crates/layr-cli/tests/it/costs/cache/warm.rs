use crate::support::{init_cost_repo, layr_bin};
use layr_testkit::{assert_cost, cost};

#[test]
fn contract() {
    cost::contract(|sb| {
        let main = init_cost_repo(sb);
        std::fs::write(main.join("layr.toml"), "[caches.build]\npath = \"out\"\nadapter = \"exec\"\n").unwrap();
        sb.layr(layr_bin(), Some(&main), ["snap", "-m", "add cache decl"]).ok().unwrap();
        // 1. Cold warm -> CacheMiss == 1
        let (_, c_miss) = sb.layr(layr_bin(), Some(&main), ["cache", "warm", "build"]).measure().unwrap();
        assert_cost!(c_miss, { CacheMiss == 1, CacheHitExact == 0, CacheHitAncestor == 0, DbOpens <= 10 });
        // Save a populated cache tree so warm exercises exact & ancestor hit + reflink/copy fallback.
        std::fs::create_dir_all(main.join("out/sub")).unwrap();
        std::fs::write(main.join("out/sub/artifact.bin"), "warm-cache-payload\n").unwrap();
        sb.layr(layr_bin(), Some(&main), ["cache", "save", "build"]).ok().unwrap();
        std::fs::remove_dir_all(main.join("out")).unwrap();
        // 2. Exact warm -> CacheHitExact == 1
        let (_, c_exact) = sb.layr(layr_bin(), Some(&main), ["cache", "warm", "build"]).measure().unwrap();
        assert_cost!(c_exact, {
            CacheHitExact == 1,
            CacheMiss == 0,
            ReflinkFiles <= 10,
            ReflinkDirs <= 10,
            CopyFallbackFiles <= 10,
            CopyFallbackBytes <= 1024,
            DbOpens <= 10,
        });
        assert!(
            c_exact.get(cost::Cost::ReflinkFiles)
                + c_exact.get(cost::Cost::ReflinkDirs)
                + c_exact.get(cost::Cost::CopyFallbackFiles)
                >= 1,
            "warm must materialize cached files via reflink or copy fallback: {c_exact:?}"
        );
        // 3. Advance HEAD by 1 commit and warm -> CacheHitAncestor == 1
        std::fs::remove_dir_all(main.join("out")).unwrap();
        std::fs::write(main.join("next.txt"), "next\n").unwrap();
        sb.layr(layr_bin(), Some(&main), ["snap", "-m", "advance head"]).ok().unwrap();
        let (_, c_anc) = sb.layr(layr_bin(), Some(&main), ["cache", "warm", "build"]).measure().unwrap();
        assert_cost!(c_anc, { CacheHitAncestor == 1, CacheHitExact == 0, CacheMiss == 0, DbOpens <= 10 });
    });
}
