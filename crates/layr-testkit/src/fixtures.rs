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

/// Seed a synthetic Rust-like tree with `count` files across `ceil(count / 10)` packages
/// (`pkg_00..`, 10 files per directory) so doubling `count` doubles both files AND Git tree
/// objects (used by O(dirty) vs O(tree) cost/scaling contracts).
pub fn seed_synthetic_rs_tree(dst: &Path, count: usize) -> Result<Template> {
    Template::ensure_and_clone_into_existing(
        "synthetic-rs-tree",
        2,
        &count.to_string(),
        dst,
        move |dir| {
            let per_dir = 10usize;
            let mut remaining = count;
            let mut d = 0usize;
            while remaining > 0 {
                let take = remaining.min(per_dir);
                for f in 0..take {
                    write_rel(
                        dir,
                        &format!("pkg_{d:02}/f_{f:03}.rs"),
                        &format!("pub const V_{d}_{f}: usize = {f};\n"),
                    )?;
                }
                remaining -= take;
                d += 1;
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

/// Initialize a bare Git repository at `path` (for `git://` remote push/pull scenarios).
pub fn init_bare_git_repo(path: &Path) -> Result<()> {
    fs::create_dir_all(path)?;
    let status = std::process::Command::new("git")
        .args(["init", "--bare", "-q"])
        .arg(path)
        .status()?;
    anyhow::ensure!(status.success(), "git init --bare failed at {}", path.display());
    Ok(())
}

/// Write an executable Unix shell shim in `dir/<tool>` reporting `version_line` for `--version`/`-V`/`-v`.
#[cfg(unix)]
pub fn write_tool_shim(dir: &Path, tool: &str, version_line: &str) -> Result<std::path::PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    fs::create_dir_all(dir)?;
    let p = dir.join(tool);
    fs::write(&p, format!("#!/bin/sh\necho '{version_line}'\n"))?;
    let mut perms = fs::metadata(&p)?.permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&p, perms)?;
    Ok(p)
}
