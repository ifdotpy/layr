//! `layr cache seed-cc`: seed `layr-cc` action cache from a warm Ninja/GN out-dir or compdb.

use crate::context::CliCtx;
use anyhow::{Result, bail};
use layr_cache::{ActionExecCtx, SeedOptions, seed_from_compdb_file, seed_from_ninja_dir};
use std::path::PathBuf;

#[derive(clap::Args, Debug, Clone)]
pub struct CacheSeedCcArgs {
    /// Ninja/GN build directory containing build.ninja (runs `ninja -t compdb`)
    #[arg(long, conflicts_with = "compdb")]
    pub ninja_dir: Option<PathBuf>,
    /// Path to an existing compile_commands.json file
    #[arg(long, conflicts_with = "ninja_dir")]
    pub compdb: Option<PathBuf>,
    /// Ninja binary to invoke with `-t compdb` (auto-detects third_party/ninja or `ninja`)
    #[arg(long)]
    pub ninja: Option<PathBuf>,
    /// Parallel worker threads (defaults to CPU count)
    #[arg(long, short = 'j')]
    pub jobs: Option<usize>,
    /// Maximum number of C/C++ compile entries to process
    #[arg(long)]
    pub limit: Option<usize>,
}

pub fn cmd_cache_seed_cc(ctx: &CliCtx, args: CacheSeedCcArgs) -> Result<()> {
    if args.ninja_dir.is_none() && args.compdb.is_none() {
        bail!("pass --ninja-dir <dir> or --compdb <file>");
    }
    let repo = ctx.open_repo()?;
    let opts = SeedOptions { jobs: args.jobs, limit: args.limit, env: ActionExecCtx::from_current_process().env };
    let report = if let Some(dir) = &args.ninja_dir {
        let abs_dir = if dir.is_absolute() { dir.clone() } else { ctx.cwd.join(dir) };
        seed_from_ninja_dir(&repo.pool, &repo.db, &abs_dir, args.ninja.as_deref(), &opts)?
    } else if let Some(compdb) = &args.compdb {
        let abs_compdb = if compdb.is_absolute() { compdb.clone() } else { ctx.cwd.join(compdb) };
        seed_from_compdb_file(&repo.pool, &repo.db, &abs_compdb, &opts)?
    } else {
        unreachable!()
    };

    ctx.emit_or(&report, || {
        println!(
            "Seeded {} objects (total={}, already_cached={}, skipped_stale={}, skipped_passthrough={}) in {}ms",
            report.seeded,
            report.total,
            report.already_cached,
            report.skipped_stale,
            report.skipped_passthrough,
            report.elapsed_ms,
        );
        if !report.passthrough_reasons.is_empty() {
            let mut items: Vec<(&String, &usize)> = report.passthrough_reasons.iter().collect();
            items.sort_by(|a, b| b.1.cmp(a.1).then_with(|| a.0.cmp(b.0)));
            for (reason, count) in items.into_iter().take(10) {
                println!("  passthrough ({count}): {reason}");
            }
        }
    })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use layr_core::Repo;
    use std::fs;
    use std::process::Command;

    #[test]
    fn cli_seed_cc_requires_input_and_seeds_compdb() {
        let root = std::env::temp_dir().join(format!("layr-cli-seed-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let home = root.join("home");
        let _repo = Repo::init(&home, "proj").unwrap();
        let ctx = CliCtx::explicit(Some(home), Some("proj".into()), None, true, root.clone()).unwrap();

        let err =
            cmd_cache_seed_cc(&ctx, CacheSeedCcArgs { ninja_dir: None, compdb: None, ninja: None, jobs: None, limit: None })
                .unwrap_err();
        assert!(err.to_string().contains("--ninja-dir"));

        if Command::new("clang++").arg("--version").output().is_ok_and(|o| o.status.success()) {
            let out = root.join("out");
            fs::create_dir_all(&out).unwrap();
            fs::write(out.join("x.cc"), "int x() { return 9; }\n").unwrap();
            assert!(
                Command::new("clang++")
                    .current_dir(&out)
                    .args(["-MMD", "-MF", "x.o.d", "-c", "x.cc", "-o", "x.o"])
                    .status()
                    .unwrap()
                    .success()
            );
            let compdb = out.join("compile_commands.json");
            fs::write(
                &compdb,
                serde_json::json!([{
                    "directory": out.to_string_lossy(),
                    "command": "sccache clang++ -MMD -MF x.o.d -c x.cc -o x.o",
                    "file": "x.cc",
                    "output": "x.o"
                }])
                .to_string(),
            )
            .unwrap();
            cmd_cache_seed_cc(
                &ctx,
                CacheSeedCcArgs { ninja_dir: None, compdb: Some(compdb), ninja: None, jobs: Some(1), limit: Some(10) },
            )
            .unwrap();
        }
        let _ = fs::remove_dir_all(&root);
    }
}
