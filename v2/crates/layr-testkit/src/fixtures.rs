//! Reusable content-addressed source fixtures backed by `Template` (cached on disk,
//! cloned via `reflink_dir_no_replace` / `reflink_file`). These materialize **source trees
//! only** — never compiled build outputs — so toolchain-version canary runs always build fresh.

use std::fs;
use std::path::Path;

use anyhow::Result;

use crate::Template;

fn write_rel(root: &Path, rel: &str, content: &str) -> Result<()> {
    let p = root.join(rel);
    if let Some(parent) = p.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(p, content)?;
    Ok(())
}

/// Seed a synthetic Rust-like tree with `count` files across 10 `pkg_00..pkg_09` packages
/// into an existing directory `dst` (used by O(dirty) vs O(tree) cost/scaling contracts).
pub fn seed_synthetic_rs_tree(dst: &Path, count: usize) -> Result<Template> {
    Template::ensure_and_clone_into_existing(
        "synthetic-rs-tree",
        1,
        &count.to_string(),
        dst,
        move |dir| {
            for d in 0..10 {
                for f in 0..(count / 10) {
                    write_rel(
                        dir,
                        &format!("pkg_{d:02}/f_{f:03}.rs"),
                        &format!("pub const V_{d}_{f}: usize = {f};\n"),
                    )?;
                }
            }
            Ok(())
        },
    )
}

/// Seed a minimal zero-dep offline Rust crate (`Cargo.toml` + `src/main.rs`) into `dst`.
pub fn seed_rust_crate(dst: &Path) -> Result<Template> {
    Template::ensure_and_clone_into_existing("rust-crate", 1, "tiny-2021", dst, |dir| {
        write_rel(
            dir,
            "Cargo.toml",
            "[package]\nname = \"tiny\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )?;
        write_rel(dir, "src/main.rs", "fn main() { println!(\"ok\"); }\n")
    })
}

/// Seed a minimal offline Node project with a local `file:./packages/demo` dependency into `dst`.
pub fn seed_node_local_pkg(dst: &Path) -> Result<Template> {
    Template::ensure_and_clone_into_existing("node-local-pkg", 1, "demo-1.0.0", dst, |dir| {
        write_rel(
            dir,
            "packages/demo/package.json",
            r#"{"name":"demo","version":"1.0.0","main":"index.js"}"#,
        )?;
        write_rel(dir, "packages/demo/index.js", "module.exports = 42;\n")?;
        write_rel(
            dir,
            "package.json",
            r#"{"name":"root","version":"1.0.0","dependencies":{"demo":"file:./packages/demo"}}"#,
        )
    })
}

/// Seed a minimal C + Ninja project (`src/hello.c` + `out/build.ninja` using `clang -MMD -MF`) into `dst`.
pub fn seed_ninja_c_app(dst: &Path) -> Result<Template> {
    Template::ensure_and_clone_into_existing("ninja-c-app", 1, "hello-clang", dst, |dir| {
        write_rel(dir, "src/hello.c", "int main(void) { return 0; }\n")?;
        write_rel(
            dir,
            "out/build.ninja",
            "rule cc\n  command = clang -MMD -MF $out.d -c $in -o $out\n  depfile = $out.d\n  deps = gcc\nbuild hello.o: cc ../src/hello.c\n",
        )
    })
}
