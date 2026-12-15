//! Layr v2 First-Class Build Caches (`layr-cache`, ADR-0006).
//!
//! Unifies:
//! - Content-addressed whole-directory warm caches (`target/`, `out/`, `node_modules/`)
//!   with `inherit-warm` ancestor lookup, native reflink materialization, and managed symlinks
//! - Build-system relocation & sweep adapters (`CargoAdapter`, `NodeAdapter`, `NinjaAdapter`)
//! - Optional C/C++ compiler action cache (`ActionCache` / `layr-cc`)
//! - Content-addressed Rust compiler action cache (`RustcActionCache` / `layr-rustc`)
//! - Incremental test result memoization (`TestCache` / `retest`)

pub mod action_cache;
pub mod adapters;
mod cache_common;
mod digest_cache;
pub mod retest;
pub mod rustc_cache;
pub mod store;

pub use action_cache::{
    ActionCache, ActionCacheRemote, ActionCacheStats, ActionExecCtx, ActionExecOutcome,
    ActionLookupOutcome, PreparedCompileMiss, RemoteActionGet, CODEGEN_ENV_VARS, EXPLAIN_ENV,
    explain_passthrough,
};
pub use adapters::{
    adapter_for_name, clamp_baseline_mtime, CacheAdapter, CacheOriginMeta, CargoAdapter,
    NinjaAdapter, NodeAdapter, NoopAdapter, RelocateContext, RelocateReport, SweepReport,
    CACHE_META_FILE,
};
pub use retest::{RetestLookup, TestCache, TestResultRecord, TestStatus};
pub use rustc_cache::{
    PreparedRustcMiss, RustcActionCache, RustcCacheStats, RustcExecCtx, RustcLookupOutcome,
    RUSTC_CODEGEN_ENV_VARS,
};
pub use store::{
    adapter_is_mtime_based, cache_native_dir, ensure_unpacked_tree,
    prepare_fuse_warm_caches, relocate_warm_native_dir, restore_selected,
    sync_workspace_source_mtimes_from_git, CacheEntryRecord, CacheManager, CacheStats, CleanReport,
    EvictReport, EvictedEntry, FuseWarmCaches, MaterializeReport, PlatformKey, SaveEviction, SourceMtimeSyncReport,
    lock_unpacked_shared, UnpackedLock, EVICT_PROTECT_RECENT_SECS,
};

#[cfg(test)]
mod tests {
    use super::*;
    use layr_core::{CacheDecl, CommitOptions, Repo};
    use rusqlite::params;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::time::{Duration, UNIX_EPOCH};

    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    fn tmp_dir(name: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "layr2-cache-{}-{}-{}",
            name,
            std::process::id(),
            rand::random::<u32>()
        ));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        p
    }

    fn write_file_all(path: &Path, data: &[u8]) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, data).unwrap();
    }

    #[test]
    fn save_cache_and_inherit_warm_from_ancestor_commit() {
        let home = tmp_dir("inherit-warm");
        let repo = Repo::init(&home, "demo").unwrap();
        let main_dir = PathBuf::from(repo.get_line("main").unwrap().unwrap().path);

        // Commit 1 (ancestor with warm cache)
        write_file_all(&main_dir.join("src/lib.rs"), b"pub fn v() -> u32 { 1 }\n");
        let c1 = repo
            .commit("main", CommitOptions { message: "c1".into(), ..Default::default() })
            .unwrap();
        let c1_oid = c1[0].oid.clone();

        // Populate a build cache dir and save it at c1
        let target_dir = main_dir.join("target");
        write_file_all(&target_dir.join("debug/libdemo.rlib"), b"FAKE-RLIB-V1");
        let platform = PlatformKey::current("rustc-1.84-test");
        let saved = CacheManager::save_cache(&repo, &c1_oid, "target", &target_dir, "cargo", &platform)
            .unwrap();
        assert_eq!(saved.commit_oid, c1_oid);
        assert_eq!(saved.cache_name, "target");
        assert!(saved.bytes >= 12);

        // Commit 2 and Commit 3 on top of c1 WITHOUT saving new caches
        write_file_all(&main_dir.join("src/lib.rs"), b"pub fn v() -> u32 { 2 }\n");
        let c2 = repo
            .commit("main", CommitOptions { message: "c2".into(), ..Default::default() })
            .unwrap();
        write_file_all(&main_dir.join("src/lib.rs"), b"pub fn v() -> u32 { 3 }\n");
        let c3 = repo
            .commit("main", CommitOptions { message: "c3".into(), ..Default::default() })
            .unwrap();
        let c3_oid = c3[0].oid.clone();

        // Exact lookup at c1 hits c1
        let exact = CacheManager::find_warm_cache(&repo, &c1_oid, "target", &platform)
            .unwrap()
            .expect("exact warm cache");
        assert_eq!(exact.commit_oid, c1_oid);
        assert_eq!(exact.tree_id, saved.tree_id);

        // Ancestor lookup at c3 inherits warm cache from c1 (skipping c2)
        let inherited = CacheManager::find_warm_cache(&repo, &c3_oid, "target", &platform)
            .unwrap()
            .expect("inherited warm cache from c1");
        assert_eq!(inherited.commit_oid, c1_oid);
        assert_eq!(inherited.tree_id, saved.tree_id);

        // Saving a closer cache at c2 makes c3 inherit c2 instead of c1
        write_file_all(&target_dir.join("debug/libdemo.rlib"), b"FAKE-RLIB-V2");
        let saved_c2 = CacheManager::save_cache(&repo, &c2[0].oid, "target", &target_dir, "cargo", &platform)
            .unwrap();
        let nearest = CacheManager::find_warm_cache(&repo, &c3_oid, "target", &platform)
            .unwrap()
            .expect("nearest warm cache");
        assert_eq!(nearest.commit_oid, c2[0].oid);
        assert_eq!(nearest.tree_id, saved_c2.tree_id);

        // Different platform/toolchain must NOT match
        let other_platform = PlatformKey::exact("linux", "x86_64", "rustc-9.99");
        assert!(CacheManager::find_warm_cache(&repo, &c3_oid, "target", &other_platform)
            .unwrap()
            .is_none());

        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn materialize_reflink_managed_symlink_and_cargo_relocation_and_cold_fallback() {
        let home = tmp_dir("materialize-cargo");
        let repo = Repo::init(&home, "rustapp").unwrap();
        let main_dir = PathBuf::from(repo.get_line("main").unwrap().unwrap().path);
        let main_prefix = main_dir.to_string_lossy().to_string();

        write_file_all(&main_dir.join("src/lib.rs"), b"pub fn hello() {}\n");
        let c1 = repo
            .commit("main", CommitOptions { message: "init".into(), ..Default::default() })
            .unwrap();
        let c1_oid = c1[0].oid.clone();

        // Build a realistic Cargo target/ fixture with embedded absolute paths in `.d` and `.fingerprint/*.json`
        let target_dir = main_dir.join("target");
        let dep_content = format!(
            "{main_prefix}/target/debug/deps/libapp-0123456789abcdef.rlib: {main_prefix}/src/lib.rs {main_prefix}/Cargo.toml\n"
        );
        let fp_json = serde_json::json!({
            "rustc": 123456,
            "features": "[]",
            "local": [{
                "CheckDepInfo": {
                    "dep_info": format!("{main_prefix}/target/debug/deps/libapp-0123456789abcdef.d"),
                    "source": format!("{main_prefix}/src/lib.rs")
                }
            }],
            "rustflags": []
        });
        write_file_all(
            &target_dir.join("debug/deps/libapp-0123456789abcdef.d"),
            dep_content.as_bytes(),
        );
        write_file_all(
            &target_dir.join("debug/deps/libapp-0123456789abcdef.rlib"),
            b"RLIB-BYTES",
        );
        write_file_all(
            &target_dir.join("debug/.fingerprint/app-0123456789abcdef/lib-app.json"),
            serde_json::to_vec_pretty(&fp_json).unwrap().as_slice(),
        );

        let platform = PlatformKey::for_adapter("cargo");
        let saved = CacheManager::save_cache(&repo, &c1_oid, "target", &target_dir, "cargo", &platform)
            .unwrap();

        // Create a second commit + new agent line
        write_file_all(&main_dir.join("src/lib.rs"), b"pub fn hello() { let _ = 1; }\n");
        let c2 = repo
            .commit("main", CommitOptions { message: "edit".into(), ..Default::default() })
            .unwrap();
        let agent_line = repo.line_new("agent-1", Some(&c2[0].oid), None).unwrap();
        let agent_root = PathBuf::from(&agent_line.path);
        let agent_prefix = agent_root.to_string_lossy().to_string();

        let decl = CacheDecl {
            path: "target".to_string(),
            adapter: "cargo".to_string(),
            history: None,
            limit_gb: None,
        };

        // Materialize into agent-1 (inherits warm cache from c1, reflinks from _unpacked, relocates paths)
        let rep = CacheManager::materialize_into_line(&repo, "agent-1", &decl, &c2[0].oid).unwrap();
        assert!(rep.warm_hit);
        assert!(!rep.exact_hit);
        assert!(!rep.cold_fallback);
        assert_eq!(rep.inherited_from.as_deref(), Some(c1_oid.as_str()));
        assert!(rep.diagnostic.is_none());
        assert_eq!(rep.native_dir, repo.project_dir.join("caches/agent-1/target"));
        assert_eq!(rep.symlink_path, agent_root.join("target"));

        // Verify hot unpacked copy exists and managed symlink points to native host cache dir
        assert!(repo
            .project_dir
            .join("caches/_unpacked")
            .join(saved.tree_id.to_hex())
            .is_dir());
        assert!(fs::symlink_metadata(&rep.symlink_path)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(fs::read_link(&rep.symlink_path).unwrap(), rep.native_dir);

        // Verify `.d` and `.fingerprint/*.json` were relocated to agent-1's path!
        let reloc_dep =
            fs::read_to_string(agent_root.join("target/debug/deps/libapp-0123456789abcdef.d"))
                .unwrap();
        assert!(reloc_dep.contains(&agent_prefix));
        assert!(!reloc_dep.contains(&main_prefix));

        let reloc_fp = fs::read_to_string(
            agent_root.join("target/debug/.fingerprint/app-0123456789abcdef/lib-app.json"),
        )
        .unwrap();
        assert!(reloc_fp.contains(&agent_prefix));
        assert!(!reloc_fp.contains(&main_prefix));
        let rel_report = rep.relocate_report.unwrap();
        assert_eq!(rel_report.rewritten_files, 2);

        // Verify CargoAdapter::sweep() removes stale duplicate fingerprint + orphaned deps artifact
        let old_fp_dir = rep
            .native_dir
            .join("debug/.fingerprint/app-aaaaaaaaaaaaaaaa");
        write_file_all(&old_fp_dir.join("lib-app.json"), b"{}");
        let old_time = UNIX_EPOCH + Duration::from_secs(1_600_000_000);
        let _ = fs::OpenOptions::new()
            .write(true)
            .open(old_fp_dir.join("lib-app.json"))
            .unwrap()
            .set_modified(old_time);
        let old_dep_file = rep.native_dir.join("debug/deps/libapp-aaaaaaaaaaaaaaaa.rlib");
        write_file_all(&old_dep_file, b"STALE-RLIB-PAYLOAD");
        let _ = fs::OpenOptions::new()
            .write(true)
            .open(&old_dep_file)
            .unwrap()
            .set_modified(old_time);

        let sweep = if crate::adapters::registry::check_runtime_gate("cargo", "sweep", &agent_root).is_ok() {
            CacheManager::sweep_line_cache(&repo, "agent-1", "target", "cargo").unwrap()
        } else {
            let err = CacheManager::sweep_line_cache(&repo, "agent-1", "target", "cargo").unwrap_err();
            assert!(
                err.to_string().contains("unsupported_version"),
                "expected unsupported_version when host cargo is below sweep floor, got: {err:#}"
            );
            CargoAdapter.sweep(&rep.native_dir).unwrap()
        };
        assert!(sweep.removed_files >= 2);
        assert!(!old_fp_dir.exists());
        assert!(!old_dep_file.exists());
        assert!(rep
            .native_dir
            .join("debug/deps/libapp-0123456789abcdef.rlib")
            .is_file());

        // Now test graceful cold fallback when fingerprint JSON is corrupted!
        let corrupt_target = main_dir.join("target_corrupt");
        write_file_all(
            &corrupt_target.join("debug/.fingerprint/app-deadbeefdeadbeef/lib-app.json"),
            b"{ NOT VALID JSON !!!",
        );
        write_file_all(
            &corrupt_target.join("debug/deps/libapp-deadbeefdeadbeef.rlib"),
            b"SHOULD-BE-WIPED",
        );
        CacheManager::save_cache(&repo, &c2[0].oid, "target", &corrupt_target, "cargo", &platform)
            .unwrap();

        let agent2 = repo.line_new("agent-2", Some(&c2[0].oid), None).unwrap();
        let rep2 = CacheManager::materialize_into_line(&repo, "agent-2", &decl, &c2[0].oid).unwrap();
        assert!(!rep2.warm_hit);
        assert!(rep2.cold_fallback);
        assert!(rep2.diagnostic.as_deref().unwrap().contains("degraded cleanly"));
        // agent-2 got a physical copy of main's `target`; a failed restore keeps it.
        assert!(rep2.preserved);
        let agent2_target = PathBuf::from(&agent2.path).join("target");
        assert!(fs::symlink_metadata(&agent2_target).unwrap().is_dir());
        assert!(agent2_target.join("debug/deps/libapp-0123456789abcdef.rlib").is_file());

        // Test clean_line_caches removes native dir and managed symlink
        let clean = CacheManager::clean_line_caches(&repo, "agent-1").unwrap();
        assert_eq!(clean.removed_dirs, 1);
        assert_eq!(clean.removed_symlinks, 1);
        assert!(!rep.native_dir.exists());
        assert!(fs::symlink_metadata(&rep.symlink_path).is_err());

        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn node_and_ninja_adapters_verify_hygiene_and_detect_violations() {
        let root = tmp_dir("node-ninja");
        let old_ws = root.join("ws-old");
        let new_ws = root.join("ws-new");
        fs::create_dir_all(&old_ws).unwrap();
        fs::create_dir_all(&new_ws).unwrap();

        // --- NodeAdapter ---
        write_file_all(&new_ws.join("package-lock.json"), b"{\"lockfileVersion\":3}");
        let lock_hash = NodeAdapter::compute_lockfile_hash(&new_ws).unwrap().unwrap();
        let nm_dir = root.join("node_modules");
        write_file_all(&nm_dir.join("pkg/cli.js"), b"console.log('ok');\n");
        fs::create_dir_all(nm_dir.join(".bin")).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("../pkg/cli.js", nm_dir.join(".bin/pkg")).unwrap();
        CacheOriginMeta {
            origin_root: Some(old_ws.to_string_lossy().to_string()),
            adapter: "npm".to_string(),
            baseline_mtime: 1_700_000_000,
            lockfile_hash: Some(lock_hash),
            ..Default::default()
        }
        .save(&nm_dir)
        .unwrap();

        let node_ctx = RelocateContext {
            old_root: Some(old_ws.clone()),
            new_root: new_ws.clone(),
            cache_dir: nm_dir.clone(),
            cache_rel_path: "node_modules".to_string(),
            baseline_mtime: 1_700_000_000,
        };
        let node_rep = NodeAdapter.relocate(&node_ctx).unwrap();
        assert_eq!(node_rep.checked_files, 1);

        // Changing lockfile must trigger stale error
        write_file_all(&new_ws.join("package-lock.json"), b"{\"lockfileVersion\":3,\"v\":2}");
        assert!(NodeAdapter.relocate(&node_ctx).is_err());

        // Restore lockfile, break symlink -> must error
        write_file_all(&new_ws.join("package-lock.json"), b"{\"lockfileVersion\":3}");
        #[cfg(unix)]
        std::os::unix::fs::symlink("../pkg/does-not-exist.js", nm_dir.join(".bin/broken")).unwrap();
        assert!(NodeAdapter.relocate(&node_ctx).is_err());

        // --- NinjaAdapter ---
        let out_dir = root.join("out");
        write_file_all(
            &out_dir.join("build.ninja"),
            b"rule cc\n  command = clang -c $in -o $out\nbuild obj/a.o: cc ../src/a.c\n",
        );
        // Construct a valid binary `.ninja_deps` v4 with a relative path record
        let mut ninja_deps = Vec::new();
        ninja_deps.extend_from_slice(b"# ninjadeps\n");
        ninja_deps.extend_from_slice(&4u32.to_le_bytes());
        let path_rec = b"../src/a.c\0\0"; // 12 bytes (multiple of 4)
        let rec_size = (path_rec.len() + 4) as u32;
        ninja_deps.extend_from_slice(&rec_size.to_le_bytes());
        ninja_deps.extend_from_slice(path_rec);
        ninja_deps.extend_from_slice(&(!0u32).to_le_bytes()); // checksum
        write_file_all(&out_dir.join(".ninja_deps"), &ninja_deps);

        let ninja_ctx = RelocateContext {
            old_root: Some(old_ws.clone()),
            new_root: new_ws.clone(),
            cache_dir: out_dir.clone(),
            cache_rel_path: "out".to_string(),
            baseline_mtime: 1_700_001_234,
        };
        let ninja_rep = NinjaAdapter.relocate(&ninja_ctx).unwrap();
        assert_eq!(ninja_rep.checked_files, 2);
        assert_eq!(ninja_rep.baseline_mtime, Some(1_700_001_234));

        // Inject a foreign absolute path into `.ninja_deps` -> must fail!
        let foreign_path = format!("{}/src/a.c", old_ws.display());
        let mut padded = foreign_path.into_bytes();
        while padded.len() % 4 != 0 {
            padded.push(0);
        }
        let rec_size2 = (padded.len() + 4) as u32;
        ninja_deps.extend_from_slice(&rec_size2.to_le_bytes());
        ninja_deps.extend_from_slice(&padded);
        ninja_deps.extend_from_slice(&(!1u32).to_le_bytes());
        write_file_all(&out_dir.join(".ninja_deps"), &ninja_deps);
        assert!(NinjaAdapter.relocate(&ninja_ctx).is_err());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn evict_lru_enforces_history_and_byte_limit() {
        let home = tmp_dir("evict-lru");
        let repo = Repo::init(&home, "evict").unwrap();
        let src = home.join("build_out");
        let platform = PlatformKey::current("rustc-evict-test");

        // Save 4 cache entries of 1000 bytes each with distinct commits and timestamps
        let mut oids = Vec::new();
        for i in 0..4u32 {
            let payload = vec![b'A' + (i as u8); 1000];
            write_file_all(&src.join("artifact.bin"), &payload);
            let commit_oid = format!("{:040x}", i + 1);
            let rec = CacheManager::save_cache(&repo, &commit_oid, "target", &src, "none", &platform)
                .unwrap();
            // Set strictly increasing timestamps so LRU order is deterministic
            let ts = 1_700_000_000 + (i as i64) * 100;
            repo.db
                .write(|tx| {
                    tx.execute(
                        "UPDATE cache_entries SET created_at = ?1, last_used_at = ?1 WHERE commit_oid = ?2",
                        params![ts, commit_oid],
                    )?;
                    Ok(())
                })
                .unwrap();
            oids.push((commit_oid, rec.tree_id));
        }

        // Also add an old action_cache entry of 600 bytes
        let act_oid = repo.pool.put_blob(&vec![b'X'; 600]).unwrap();
        repo.db
            .write(|tx| {
                tx.execute(
                    "INSERT INTO action_cache(key, object_id, bytes, created_at, last_used_at)
                     VALUES('cc:old', ?1, 600, 1699999000, 1699999000)",
                    params![act_oid.to_hex()],
                )?;
                Ok(())
            })
            .unwrap();

        // Step 1: Enforce history = 2 (with generous byte limit) -> evicts oldest 2 of 4 cache entries
        let r1 = CacheManager::evict_lru(&repo, 2, 100_000).unwrap();
        assert_eq!(r1.evicted_cache_entries, 2);
        assert_eq!(r1.evicted_action_entries, 0);
        assert_eq!(r1.freed_bytes, 2000);
        assert!(CacheManager::find_warm_cache(&repo, &oids[0].0, "target", &platform)
            .unwrap()
            .is_none());
        assert!(CacheManager::find_warm_cache(&repo, &oids[1].0, "target", &platform)
            .unwrap()
            .is_none());
        assert!(CacheManager::find_warm_cache(&repo, &oids[2].0, "target", &platform)
            .unwrap()
            .is_some());
        assert!(CacheManager::find_warm_cache(&repo, &oids[3].0, "target", &platform)
            .unwrap()
            .is_some());

        // Step 2: Enforce byte limit = 1200 -> evicts old action_cache (600B) and oldest surviving cache (1000B)
        // Re-pin oids[2] older than oids[3] after the find_warm_cache touch above
        repo.db
            .write(|tx| {
                tx.execute(
                    "UPDATE cache_entries SET last_used_at = 1700000200 WHERE commit_oid = ?1",
                    params![oids[2].0],
                )?;
                tx.execute(
                    "UPDATE cache_entries SET last_used_at = 1700000300 WHERE commit_oid = ?1",
                    params![oids[3].0],
                )?;
                Ok(())
            })
            .unwrap();

        let r2 = CacheManager::evict_lru(&repo, 10, 1200).unwrap();
        assert_eq!(r2.evicted_action_entries, 1);
        assert_eq!(r2.evicted_cache_entries, 1);
        assert!(r2.remaining_bytes <= 1200);

        let st = CacheManager::stats(&repo).unwrap();
        assert_eq!(st.cache_entry_count, 1);
        assert_eq!(st.action_cache_count, 0);
        assert_eq!(st.entries[0].commit_oid, oids[3].0);

        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn action_cache_layr_cc_round_trip_hit_without_rerunning_compiler() {
        let home = tmp_dir("action-cache");
        let repo = Repo::init(&home, "ccproj").unwrap();
        let work = home.join("work");
        fs::create_dir_all(&work).unwrap();

        // Build a portable wrapper script named `cc` that counts `-c` invocations and delegates to real `cc`
        // (or falls back to deterministic object emission if no system `cc` exists).
        let counter_file = work.join("compile_count.txt");
        let wrapper_cc = work.join("cc");
        let has_real_cc = std::process::Command::new("/usr/bin/cc")
            .arg("--version")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);

        let script = if has_real_cc {
            format!(
                r#"#!/bin/sh
set -e
is_compile=0
for arg in "$@"; do
  if [ "$arg" = "-c" ]; then
    is_compile=1
  fi
done
if [ "$is_compile" = "1" ]; then
  echo 1 >> "{}"
fi
exec /usr/bin/cc "$@"
"#,
                counter_file.display()
            )
        } else {
            format!(
                r#"#!/bin/sh
set -e
if [ "$1" = "--version" ]; then
  echo "portable-mock-cc 1.0"
  exit 0
fi
if [ "$1" = "-E" ]; then
  shift
  for a in "$@"; do last="$a"; done
  cat "$last"
  exit 0
fi
out=""
src=""
prev=""
for a in "$@"; do
  if [ "$prev" = "-o" ]; then out="$a"; prev=""; continue; fi
  if [ "$a" = "-o" ]; then prev="-o"; continue; fi
  case "$a" in -*) ;; *) src="$a" ;; esac
done
echo 1 >> "{}"
printf "MOCKOBJ:" > "$out"
cat "$src" >> "$out"
"#,
                counter_file.display()
            )
        };

        write_file_all(&wrapper_cc, script.as_bytes());
        #[cfg(unix)]
        fs::set_permissions(&wrapper_cc, fs::Permissions::from_mode(0o755)).unwrap();

        let src_h = work.join("val.h");
        let src_c = work.join("foo.c");
        let out_o = work.join("foo.o");
        let out_d = work.join("foo.d");
        write_file_all(&src_h, b"#define MAGIC_VAL 42\n");
        write_file_all(
            &src_c,
            b"#include \"val.h\"\nint answer(void) { return MAGIC_VAL; }\n",
        );

        let mut args = vec![
            wrapper_cc.to_string_lossy().to_string(),
            "-O2".to_string(),
            "-c".to_string(),
            src_c.to_string_lossy().to_string(),
            "-o".to_string(),
            out_o.to_string_lossy().to_string(),
        ];
        if has_real_cc {
            args.push("-MMD".to_string());
            args.push("-MF".to_string());
            args.push(out_d.to_string_lossy().to_string());
        }

        // 1st invocation -> cache MISS, invokes real compiler once
        let rc1 = ActionCache::exec_compiler(&repo.pool, &repo.db, &args);
        assert_eq!(rc1, 0);
        assert!(out_o.is_file());
        let first_obj_bytes = fs::read(&out_o).unwrap();
        assert!(!first_obj_bytes.is_empty());
        if has_real_cc {
            assert!(out_d.is_file());
        }
        let count1 = fs::read_to_string(&counter_file).unwrap().lines().count();
        assert_eq!(count1, 1);

        // Delete output files and invoke a 2nd time -> cache HIT, MUST NOT re-run compiler!
        fs::remove_file(&out_o).unwrap();
        let _ = fs::remove_file(&out_d);
        let rc2 = ActionCache::exec_compiler(&repo.pool, &repo.db, &args);
        assert_eq!(rc2, 0);
        assert!(out_o.is_file());
        assert_eq!(fs::read(&out_o).unwrap(), first_obj_bytes);
        if has_real_cc {
            assert!(out_d.is_file());
        }
        let count2 = fs::read_to_string(&counter_file).unwrap().lines().count();
        assert_eq!(count2, 1, "cache hit must not re-run the compiler");

        // Verify stats & zero_stats
        let st = ActionCache::stats(&repo.db).unwrap();
        assert_eq!(st.misses, 1);
        assert_eq!(st.hits, 1);
        assert_eq!(st.stored_entries, 1);

        // Edit included header -> MUST invalidate cache (2nd compile)
        if has_real_cc {
            write_file_all(&src_h, b"#define MAGIC_VAL 99\n");
            let rc3 = ActionCache::exec_compiler(&repo.pool, &repo.db, &args);
            assert_eq!(rc3, 0);
            let count3 = fs::read_to_string(&counter_file).unwrap().lines().count();
            assert_eq!(count3, 2, "header change must invalidate action cache");
        }

        // Rust / non-C commands MUST pass through transparently without caching
        let pt = ActionCache::exec_compiler_detailed(
            &repo.pool,
            &repo.db,
            &["rustc".to_string(), "--version".to_string()],
        )
        .unwrap();
        assert!(matches!(pt, ActionExecOutcome::Passthrough { exit_code: 0 }));

        ActionCache::zero_stats(&repo.db).unwrap();
        let st_zero = ActionCache::stats(&repo.db).unwrap();
        assert_eq!(st_zero.hits, 0);
        assert_eq!(st_zero.misses, 0);
        assert_eq!(st_zero.passthroughs, 0);
        assert!(st_zero.stored_entries >= 1);

        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn retest_cache_hits_when_inputs_unchanged_and_misses_on_change() {
        let home = tmp_dir("retest-cache");
        let repo = Repo::init(&home, "retest").unwrap();
        let ws = home.join("ws");
        write_file_all(&ws.join("src/math.rs"), b"pub fn add(a: i32, b: i32) -> i32 { a + b }\n");
        write_file_all(&ws.join("tests/math_test.rs"), b"#[test] fn t() { assert_eq!(1+1, 2); }\n");

        let inputs = vec![
            PathBuf::from("src/math.rs"),
            PathBuf::from("tests/math_test.rs"),
        ];

        // Initially a miss
        let miss1 = TestCache::check(&repo.pool, &repo.db, "unit::math", &ws, &inputs).unwrap();
        assert!(!miss1.is_hit());

        // Record passing test result
        let rec = TestCache::record(
            &repo.pool,
            &repo.db,
            "unit::math",
            &ws,
            &inputs,
            TestStatus::Pass,
            0,
            42,
            "ok".to_string(),
            String::new(),
        )
        .unwrap();

        // Check again with identical inputs -> instant CACHED_PASS
        let hit = TestCache::check(&repo.pool, &repo.db, "unit::math", &ws, &inputs).unwrap();
        assert!(hit.is_cached_pass());
        match hit {
            RetestLookup::CachedPass(got) => {
                assert_eq!(got.test_name, "unit::math");
                assert_eq!(got.input_hash, rec.input_hash);
                assert_eq!(got.duration_ms, 42);
            }
            other => panic!("expected CachedPass, got {other:?}"),
        }

        // Different test name with same inputs -> miss
        let other_test =
            TestCache::check(&repo.pool, &repo.db, "unit::other", &ws, &inputs).unwrap();
        assert!(!other_test.is_hit());

        // Modify one input file -> must miss!
        write_file_all(
            &ws.join("src/math.rs"),
            b"pub fn add(a: i32, b: i32) -> i32 { a + b + 1 }\n",
        );
        let after_edit =
            TestCache::check(&repo.pool, &repo.db, "unit::math", &ws, &inputs).unwrap();
        assert!(!after_edit.is_hit());

        // Record a failing run on the edited input -> CachedFail
        TestCache::record(
            &repo.pool,
            &repo.db,
            "unit::math",
            &ws,
            &inputs,
            TestStatus::Fail,
            101,
            15,
            String::new(),
            "assertion failed".to_string(),
        )
        .unwrap();
        let hit_fail =
            TestCache::check(&repo.pool, &repo.db, "unit::math", &ws, &inputs).unwrap();
        assert!(matches!(hit_fail, RetestLookup::CachedFail(_)));

        // Unified CacheManager::stats() reflects retest entries
        let st = CacheManager::stats(&repo).unwrap();
        assert_eq!(st.retest_cache_count, 2);

        let cleared = TestCache::clear_all(&repo.db).unwrap();
        assert_eq!(cleared, 2);

        let _ = fs::remove_dir_all(&home);
    }

    #[cfg(unix)]
    #[test]
    fn check_tools_use_only_declared_versions_in_the_effective_environment() {
        let check_tools = |tools: &[String], env: &_| adapters::check_tools(tools, env, |bin| Some(std::process::Command::new(bin)));
        let dir = tmp_dir("check-tools");
        let make = |name: &str, body: &str| {
            let bin = dir.join(name);
            fs::write(&bin, format!("#!/bin/sh\n[ \"$1\" = --version ] || exit 1\n{body}\n")).unwrap();
            fs::set_permissions(bin, fs::Permissions::from_mode(0o755)).unwrap();
        };
        make("node", "echo \"$VERSION\"");
        make("pnpm", "echo 10");
        make("rustc", "echo called > \"$PATH/called\"");
        make("rogue", "echo called > \"$PATH/called\"");
        let tools = ["node".into(), "pnpm".into()];
        let mut env = std::collections::BTreeMap::from([
            ("PATH".into(), dir.to_string_lossy().to_string()), ("VERSION".into(), "v22".into()),
        ]);
        assert_eq!(check_tools(&[], &env), Some(vec![]));
        let before = check_tools(&tools, &env).unwrap();
        assert!(before[0].ends_with(":v22") && before[1].ends_with(":10"));
        env.insert("VERSION".into(), "v24".into());
        let next = check_tools(&tools, &env).unwrap();
        assert_ne!(before[0], next[0]);
        assert_eq!(before[1], next[1]);
        make("pnpm", "echo 11");
        assert_ne!(check_tools(&tools, &env).unwrap()[1], next[1]);
        assert_eq!(check_tools(&["rogue".into()], &env), None);
        assert!(!dir.join("called").exists());
        make("pnpm", "echo 11; exit 1");
        assert_eq!(check_tools(&tools, &env), None);
        make("pnpm", "echo ' '");
        assert_eq!(check_tools(&tools, &env), None);
        env.insert("PATH".into(), dir.join("absent").to_string_lossy().to_string());
        assert_eq!(check_tools(&["node".into()], &env), None);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn platform_key_probes_host_toolchains() {
        let p_cargo = PlatformKey::current("cargo");
        assert_eq!(p_cargo.os, std::env::consts::OS);
        assert_eq!(p_cargo.arch, std::env::consts::ARCH);
        assert!(
            p_cargo.toolchain.contains("rustc"),
            "expected rustc version probe, got {}",
            p_cargo.toolchain
        );

        let p_explicit = PlatformKey::current("custom-tc-1");
        assert_eq!(p_explicit.toolchain, "custom-tc-1");
    }

    #[test]
    fn cache_timestamp_ignores_metadata_without_changing_the_tree() -> anyhow::Result<()> {
        let home = tmp_dir("cache-mtime");
        let repo = Repo::init(&home, "demo")?;
        let root = home.join("cache");
        fs::create_dir_all(root.join("sub"))?;
        let expected = 1_600_000_000;
        for (path, delta) in [("sub/output", 0), (CACHE_META_FILE, 30), ("sub/.layr-cache-meta.json", 10)] {
            fs::File::create(root.join(path))?.set_modified(UNIX_EPOCH + Duration::from_secs(expected + delta))?;
        }
        fs::File::open(root.join("sub"))?.set_modified(UNIX_EPOCH + Duration::from_secs(expected - 1))?;
        let (tree, bytes, newest) = repo.pool.ingest_cache_with_mtime(&root, CACHE_META_FILE)?;
        assert_eq!(newest, Some(expected as i64));
        assert_eq!((tree, bytes), repo.pool.ingest_dir_as_cache_tree(&root)?);
        fs::remove_dir_all(&home)?;
        Ok(())
    }

    #[test]
    fn graph_platform_follows_checkout_compilers() -> anyhow::Result<()> {
        let root = tmp_dir("pinned");
        let clang = root.join("third_party/llvm-build/Release+Asserts/cr_build_revision");
        let rust = root.join("third_party/rust-toolchain/VERSION");
        let key = || PlatformKey::for_workspace("gn", &root);
        write_file_all(&clang, b"clang-rev-a");
        let a = key();
        assert!(a.known());
        write_file_all(&rust, b"rust-rev-1");
        let b = key();
        assert_ne!(a, b);
        write_file_all(&clang, b"clang-rev-b");
        assert_ne!(key(), b);
        write_file_all(&clang, b"clang-rev-a");
        assert_eq!(key(), b);
        write_file_all(&rust, b"");
        assert!(!key().known());
        fs::remove_dir_all(&root)?;
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn platform_key_tracks_tool_replacement() -> anyhow::Result<()> {
        // Keep the fake PATH local to this test process.
        if std::env::var_os("LAYR_TEST_TOOL_PATH").is_none() {
            let bin = tmp_dir("fake-node");
            let status = std::process::Command::new(std::env::current_exe()?)
                .args(["--exact", "tests::platform_key_tracks_tool_replacement"])
                .env("LAYR_TEST_TOOL_PATH", &bin).env("PATH", &bin).status()?;
            fs::remove_dir_all(bin)?;
            assert!(status.success());
            return Ok(());
        }
        let node = PathBuf::from(std::env::var_os("LAYR_TEST_TOOL_PATH").unwrap()).join("node");
        for version in ["v22", "v24"] {
            fs::write(&node, format!("#!/bin/sh\necho {version}\n"))?;
            fs::set_permissions(&node, fs::Permissions::from_mode(0o755))?;
            assert_eq!(PlatformKey::for_adapter("node").toolchain, version);
        }
        fs::remove_file(node)?;
        assert!(!PlatformKey::for_adapter("node").known());
        Ok(())
    }

    #[test]
    fn warm_cargo_cache_never_false_fresh_on_broken_syntax_and_stays_fresh_on_unchanged() -> anyhow::Result<()> {
        use std::process::Command;

        let home = tmp_dir("cargo-soundness");
        let repo = Repo::init(&home, "demo")?;
        let main = PathBuf::from(repo.get_line("main")?.unwrap().path);
        write_file_all(&main.join("Cargo.toml"), br#"[package]
name = "demo"
version = "0.1.0"
edition = "2021"
[dependencies]
helper = { path = "helper" }
"#);
        write_file_all(&main.join("helper/Cargo.toml"), br#"[package]
name = "helper"
version = "0.1.0"
edition = "2021"
[lib]
proc-macro = true
"#);
        write_file_all(&main.join("helper/src/lib.rs"), br#"
extern crate proc_macro;
#[proc_macro]
pub fn id(input: proc_macro::TokenStream) -> proc_macro::TokenStream { input }
"#);
        write_file_all(&main.join("build.rs"), br#"fn main() { println!("cargo:rustc-env=MARKER=ok"); }"#);
        write_file_all(&main.join("src/main.rs"), br#"fn main() { println!("{}:{}", env!("MARKER"), helper::id!(demo::f())); }"#);
        write_file_all(&main.join("src/lib.rs"), b"pub fn f() -> u32 { 42 }\n");
        write_file_all(&main.join("layr.toml"), b"[caches.target]\npath='target'\nadapter='cargo'\n");
        let commit = |message: &str| repo.commit("main", CommitOptions { message: message.into(), ..Default::default() })
            .map(|entries| entries[0].oid.clone());
        let build = |dir: &Path| Command::new("cargo")
            .args(["build", "--offline", "--message-format=json-render-diagnostics"])
            .env("CARGO_TARGET_DIR", dir.join("target")).env("CARGO_INCREMENTAL", "1")
            .current_dir(dir).output();
        let units = |out: &std::process::Output| {
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).lines().filter(|line| {
                let v: serde_json::Value = serde_json::from_str(line).unwrap();
                v["reason"] == "compiler-artifact" && v["fresh"] == false
            }).count()
        };
        let output = |dir: &Path| Command::new(dir.join("target/debug/demo")).output();
        let c1 = commit("valid")?;
        let cold = units(&build(&main)?);
        let expected = output(&main)?;
        assert!(expected.status.success() && expected.stdout == b"ok:42\n");
        let plat = PlatformKey::for_adapter("cargo");
        CacheManager::save_cache(&repo, &c1, "target", &main.join("target"), "cargo", &plat)?;
        let decl = adapters::workspace_cache(None);
        let restore = |name, rev| CacheManager::materialize_into_line_with_platform(&repo, name, "target", &decl, rev, &plat);

        let exact = PathBuf::from(repo.line_new("fresh", Some(&c1), None)?.path);
        assert!(restore("fresh", &c1)?.exact_hit);
        let warm = units(&build(&exact)?);
        assert!(warm < cold, "warm {warm}, cold {cold}");
        assert_eq!(output(&exact)?, expected);

        // A same-size dirty edit must recompile, even if its mtime predates the cache.
        let src = exact.join("src/lib.rs");
        fs::write(&src, b"pub fn f() -> u32 { ?? }\n")?;
        fs::File::open(src)?.set_modified(UNIX_EPOCH + Duration::from_secs(10))?;
        restore("fresh", &c1)?;
        assert!(!build(&exact)?.status.success());

        fs::write(main.join("src/lib.rs"), b"pub fn f() -> u32 { BROKEN_SYNTAX }\n")?;
        let c2 = commit("broken")?;
        let broken = PathBuf::from(repo.line_new("broken", Some(&c2), None)?.path);
        let hit = restore("broken", &c2)?;
        assert!(hit.warm_hit && !hit.exact_hit);
        let control = PathBuf::from(repo.line_new("cold", Some(&c2), None)?.path);
        let (cold, warm) = (build(&control)?, build(&broken)?);
        assert_eq!(cold.status, warm.status);
        for out in [cold, warm] {
            assert!(!out.status.success() && String::from_utf8_lossy(&out.stderr).contains("BROKEN_SYNTAX"));
        }
        fs::remove_dir_all(&home)?;
        Ok(())
    }

    #[test]
    fn action_cache_issue_461_soundness_regressions() {
        use std::process::Command;
        let cc_path = Path::new("/usr/bin/cc");
        if !cc_path.is_file() {
            return;
        }
        let cc = cc_path.to_string_lossy().to_string();
        let home = tmp_dir("action-cache-461");
        let repo = Repo::init(&home, "cc461").unwrap();
        let work = home.join("work");
        fs::create_dir_all(work.join("first")).unwrap();
        fs::create_dir_all(work.join("second")).unwrap();
        fs::create_dir_all(work.join("left")).unwrap();
        fs::create_dir_all(work.join("right")).unwrap();
        fs::create_dir_all(work.join("one")).unwrap();
        fs::create_dir_all(work.join("two")).unwrap();
        fs::create_dir_all(work.join("a")).unwrap();
        fs::create_dir_all(work.join("b")).unwrap();

        let link_and_run = |obj: &Path, bin: &Path| -> i32 {
            let status = Command::new(&cc)
                .arg(obj)
                .arg("-o")
                .arg(bin)
                .status()
                .expect("link test obj");
            assert!(status.success(), "link failed for {}", obj.display());
            Command::new(bin)
                .status()
                .expect("run test bin")
                .code()
                .unwrap_or(-1)
        };

        // Case 3a: newly preferred header earlier in -I search order MUST invalidate cache
        // AND update the emitted depfile.
        let main_c = work.join("main.c");
        write_file_all(
            &main_c,
            b"#include <number.h>\nint main(void) { return NUMBER; }\n",
        );
        let second_h = work.join("second/number.h");
        write_file_all(&second_h, b"#define NUMBER 11\n");

        let obj_o = work.join("obj.o");
        let obj_d = work.join("obj.d");
        let app_bin = work.join("app");
        let build_args = vec![
            cc.clone(),
            format!("-I{}", work.join("first").display()),
            format!("-I{}", work.join("second").display()),
            "-MMD".to_string(),
            "-MF".to_string(),
            obj_d.to_string_lossy().to_string(),
            "-c".to_string(),
            main_c.to_string_lossy().to_string(),
            "-o".to_string(),
            obj_o.to_string_lossy().to_string(),
        ];

        let r1 = ActionCache::exec_compiler_detailed(&repo.pool, &repo.db, &build_args).unwrap();
        assert!(matches!(r1, ActionExecOutcome::Miss { exit_code: 0, .. }));
        assert_eq!(link_and_run(&obj_o, &app_bin), 11);
        assert!(fs::read_to_string(&obj_d).unwrap().contains("second/number.h"));

        // Introduce first/number.h earlier in include search order -> MUST NOT reuse 11!
        let first_h = work.join("first/number.h");
        write_file_all(&first_h, b"#define NUMBER 22\n");
        let r2 = ActionCache::exec_compiler_detailed(&repo.pool, &repo.db, &build_args).unwrap();
        assert!(matches!(r2, ActionExecOutcome::Miss { exit_code: 0, .. }));
        assert_eq!(link_and_run(&obj_o, &app_bin), 22);
        let d2 = fs::read_to_string(&obj_d).unwrap();
        assert!(
            d2.contains("first/number.h") && !d2.contains("second/number.h"),
            "expected first/number.h in depfile, got:\n{d2}"
        );

        // Case 5 (C/C++): same-size header edit with restored mtime MUST still invalidate cache.
        let orig_mtime = fs::metadata(&first_h).unwrap().modified().unwrap();
        write_file_all(&first_h, b"#define NUMBER 33\n");
        let times = fs::FileTimes::new().set_modified(orig_mtime);
        fs::OpenOptions::new()
            .write(true)
            .open(&first_h)
            .unwrap()
            .set_times(times)
            .unwrap();
        let r3 = ActionCache::exec_compiler_detailed(&repo.pool, &repo.db, &build_args).unwrap();
        assert!(matches!(r3, ActionExecOutcome::Miss { exit_code: 0, .. }));
        assert_eq!(link_and_run(&obj_o, &app_bin), 33);

        // Case 6 (C/C++): different output dirs hit cached .o while emitting exact fresh depfile
        // with uncorrupted target name (`b/libsample.o`, NOT `a/libsample.o` or `b/libsbmple.o`).
        let a_o = work.join("a/libsample.o");
        let a_d = work.join("a/sample.d");
        let b_o = work.join("b/libsample.o");
        let b_d = work.join("b/sample.d");
        let args_a = vec![
            cc.clone(),
            format!("-I{}", work.join("first").display()),
            "-MMD".to_string(),
            "-MF".to_string(),
            a_d.to_string_lossy().to_string(),
            "-c".to_string(),
            main_c.to_string_lossy().to_string(),
            "-o".to_string(),
            a_o.to_string_lossy().to_string(),
        ];
        let args_b = vec![
            cc.clone(),
            format!("-I{}", work.join("first").display()),
            "-MMD".to_string(),
            "-MF".to_string(),
            b_d.to_string_lossy().to_string(),
            "-c".to_string(),
            main_c.to_string_lossy().to_string(),
            "-o".to_string(),
            b_o.to_string_lossy().to_string(),
        ];
        let ra = ActionCache::exec_compiler_detailed(&repo.pool, &repo.db, &args_a).unwrap();
        assert!(matches!(ra, ActionExecOutcome::Miss { exit_code: 0, .. }));
        let rb = ActionCache::exec_compiler_detailed(&repo.pool, &repo.db, &args_b).unwrap();
        assert!(
            matches!(rb, ActionExecOutcome::Hit { .. }),
            "expected .o hit across output dirs, got {rb:?}"
        );
        let bd = fs::read_to_string(&b_d).unwrap();
        assert!(
            bd.contains(&format!("{}:", b_o.display())),
            "depfile target must match b/libsample.o, got:\n{bd}"
        );
        assert!(
            !bd.contains(&a_o.display().to_string()),
            "depfile leaked producer path a/libsample.o:\n{bd}"
        );

        // Case 3b: identical header bytes reached via -Ileft vs -Iright produce exact depfile path.
        write_file_all(&work.join("left/number.h"), b"#define NUMBER 44\n");
        write_file_all(&work.join("right/number.h"), b"#define NUMBER 44\n");
        let left_d = work.join("left.d");
        let right_d = work.join("right.d");
        let left_o = work.join("left.o");
        let right_o = work.join("right.o");
        let rc_left = ActionCache::exec_compiler(
            &repo.pool,
            &repo.db,
            &[
                cc.clone(),
                format!("-I{}", work.join("left").display()),
                "-MMD".to_string(),
                "-MF".to_string(),
                left_d.to_string_lossy().to_string(),
                "-c".to_string(),
                main_c.to_string_lossy().to_string(),
                "-o".to_string(),
                left_o.to_string_lossy().to_string(),
            ],
        );
        assert_eq!(rc_left, 0);
        let rc_right = ActionCache::exec_compiler(
            &repo.pool,
            &repo.db,
            &[
                cc.clone(),
                format!("-I{}", work.join("right").display()),
                "-MMD".to_string(),
                "-MF".to_string(),
                right_d.to_string_lossy().to_string(),
                "-c".to_string(),
                main_c.to_string_lossy().to_string(),
                "-o".to_string(),
                right_o.to_string_lossy().to_string(),
            ],
        );
        assert_eq!(rc_right, 0);
        assert!(fs::read_to_string(&left_d).unwrap().contains("left/number.h"));
        assert!(fs::read_to_string(&right_d).unwrap().contains("right/number.h"));

        // Case 4 (C/C++): `__FILE__` without `#include` MUST NOT collide across source paths.
        let one_c = work.join("one/sample.c");
        let two_c = work.join("two/sample.c");
        let file_src = b"const char *where_am_i(void) { return __FILE__; }\n";
        write_file_all(&one_c, file_src);
        write_file_all(&two_c, file_src);
        let driver_c = work.join("driver.c");
        write_file_all(
            &driver_c,
            b"#include <stdio.h>\nextern const char *where_am_i(void);\nint main(void) { puts(where_am_i()); return 0; }\n",
        );
        let sample_o = work.join("sample.o");
        let r_one = ActionCache::exec_compiler_detailed(
            &repo.pool,
            &repo.db,
            &[
                cc.clone(),
                "-c".to_string(),
                one_c.to_string_lossy().to_string(),
                "-o".to_string(),
                sample_o.to_string_lossy().to_string(),
            ],
        )
        .unwrap();
        assert!(matches!(r_one, ActionExecOutcome::Miss { exit_code: 0, .. }));
        let r_two = ActionCache::exec_compiler_detailed(
            &repo.pool,
            &repo.db,
            &[
                cc.clone(),
                "-c".to_string(),
                two_c.to_string_lossy().to_string(),
                "-o".to_string(),
                sample_o.to_string_lossy().to_string(),
            ],
        )
        .unwrap();
        assert!(
            matches!(r_two, ActionExecOutcome::Miss { exit_code: 0, .. }),
            "different source path with __FILE__ must miss cache, got {r_two:?}"
        );
        let show_bin = work.join("show_file");
        let st_link = Command::new(&cc)
            .arg(&driver_c)
            .arg(&sample_o)
            .arg("-o")
            .arg(&show_bin)
            .status()
            .unwrap();
        assert!(st_link.success());
        let out_where = Command::new(&show_bin).output().unwrap();
        let printed = String::from_utf8_lossy(&out_where.stdout);
        assert!(
            printed.trim().ends_with("two/sample.c"),
            "expected two/sample.c from __FILE__, got: {printed:?}"
        );

        // Wall-clock macro (`__TIME__`) MUST pass through transparently without caching.
        let time_c = work.join("time.c");
        let time_o = work.join("time.o");
        write_file_all(&time_c, b"const char *built(void) { return __TIME__; }\n");
        let r_time = ActionCache::exec_compiler_detailed(
            &repo.pool,
            &repo.db,
            &[
                cc.clone(),
                "-c".to_string(),
                time_c.to_string_lossy().to_string(),
                "-o".to_string(),
                time_o.to_string_lossy().to_string(),
            ],
        )
        .unwrap();
        assert!(matches!(r_time, ActionExecOutcome::Passthrough { exit_code: 0 }));

        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn direct_unpack_materializes_and_relocates_without_creating_unpacked_copy() {
        let home = tmp_dir("direct-unpack");
        let repo = Repo::init(&home, "rustapp").unwrap();
        let main_dir = PathBuf::from(repo.get_line("main").unwrap().unwrap().path);
        let main_prefix = main_dir.to_string_lossy().to_string();

        write_file_all(&main_dir.join("src/lib.rs"), b"pub fn direct() -> u32 { 42 }\n");
        let c1 = repo
            .commit("main", CommitOptions { message: "init".into(), ..Default::default() })
            .unwrap()[0]
            .oid
            .clone();

        let target_dir = main_dir.join("target");
        write_file_all(
            &target_dir.join("debug/deps/libdirect.d"),
            format!("{main_prefix}/target/debug/deps/libdirect.rlib: {main_prefix}/src/lib.rs\n")
                .as_bytes(),
        );
        write_file_all(&target_dir.join("debug/deps/libdirect.rlib"), b"DIRECT-RLIB");

        let platform = PlatformKey::for_adapter("cargo");
        let saved = CacheManager::save_cache(&repo, &c1, "target", &target_dir, "cargo", &platform)
            .unwrap();

        let ci_line = repo.line_new("ci-line", Some(&c1), None).unwrap();
        let ci_prefix = PathBuf::from(&ci_line.path).to_string_lossy().to_string();
        let decl = CacheDecl {
            path: "target".to_string(),
            adapter: "cargo".to_string(),
            history: None,
            limit_gb: None,
        };

        let rep = CacheManager::materialize_into_line_with_options(
            &repo,
            "ci-line",
            "target",
            &decl,
            &c1,
            &platform,
            true,
        )
        .unwrap();
        assert!(rep.warm_hit);
        assert!(rep.exact_hit);
        assert!(!rep.cold_fallback);
        assert!(
            !repo
                .project_dir
                .join("caches/_unpacked")
                .join(saved.tree_id.to_hex())
                .exists(),
            "direct_unpack must not create caches/_unpacked/<tree_id>"
        );
        let dep = fs::read_to_string(
            PathBuf::from(&ci_line.path).join("target/debug/deps/libdirect.d"),
        )
        .unwrap();
        assert!(dep.contains(&ci_prefix));
        assert!(!dep.contains(&main_prefix));
        assert_eq!(
            fs::read(PathBuf::from(&ci_line.path).join("target/debug/deps/libdirect.rlib"))
                .unwrap(),
            b"DIRECT-RLIB"
        );

        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn cargo_sweep_preserves_same_session_feature_units_and_relocate_fixes_build_output_and_cmake() {
        let dir = tmp_dir("cargo-sweep-cmake");
        let target = dir.join("target");
        let old_root = "/old/ci/warm/lines/main";
        let new_root = dir.join("ws");
        fs::create_dir_all(&new_root).unwrap();

        let now = std::time::SystemTime::now();
        let prev_warm = now - Duration::from_secs(7200);
        let restored_baseline = now - Duration::from_secs(14 * 86_400);
        let stale = now - Duration::from_secs(10 * 86_400);
        let restored_baseline_secs = restored_baseline
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        fs::create_dir_all(&target).unwrap();
        CacheOriginMeta {
            origin_root: Some(old_root.to_string()),
            adapter: "cargo".to_string(),
            baseline_mtime: restored_baseline_secs,
            ..Default::default()
        }
        .save(&target)
        .unwrap();

        // Live sibling units: newest (`now`), cached sibling from 2h ago (`prev_warm`),
        // untouched baseline-restored sibling (`restored_baseline`), plus genuinely stale 10d-old unit.
        let fp_live_a = target.join("debug/.fingerprint/highs-sys-1111111111111111/run-build-script.json");
        let fp_live_b = target.join("debug/.fingerprint/highs-sys-2222222222222222/run-build-script.json");
        let fp_live_base = target.join("debug/.fingerprint/highs-sys-4444444444444444/run-build-script.json");
        let fp_stale = target.join("debug/.fingerprint/highs-sys-3333333333333333/run-build-script.json");
        write_file_all(&fp_live_a, b"{}");
        write_file_all(&fp_live_b, b"{}");
        write_file_all(&fp_live_base, b"{}");
        write_file_all(&fp_stale, b"{}");
        fs::OpenOptions::new().write(true).open(&fp_live_a).unwrap().set_modified(now).unwrap();
        fs::OpenOptions::new().write(true).open(&fp_live_b).unwrap().set_modified(prev_warm).unwrap();
        fs::OpenOptions::new().write(true).open(&fp_live_base).unwrap().set_modified(restored_baseline).unwrap();
        fs::OpenOptions::new().write(true).open(&fp_stale).unwrap().set_modified(stale).unwrap();

        // Matching build dirs: live + stale
        let build_live_b = target.join("debug/build/highs-sys-2222222222222222");
        write_file_all(
            &build_live_b.join("output"),
            format!("cargo:rustc-link-search=native={old_root}/target/debug/build/highs-sys-2222222222222222/out/lib\n").as_bytes(),
        );
        write_file_all(
            &build_live_b.join("root-output"),
            format!("{old_root}/target/debug/build/highs-sys-2222222222222222/out\n").as_bytes(),
        );
        write_file_all(
            &build_live_b.join("out/build/CMakeCache.txt"),
            format!("CMAKE_CACHEFILE_DIR:INTERNAL={old_root}/target/debug/build/highs-sys-2222222222222222/out/build\n").as_bytes(),
        );
        let build_stale = target.join("debug/build/highs-sys-3333333333333333");
        write_file_all(&build_stale.join("out/build/CMakeCache.txt"), b"stale");

        let sweep = CargoAdapter.sweep(&target).unwrap();
        assert!(sweep.removed_files >= 2);
        assert!(fp_live_a.is_file(), "newest live unit must be kept");
        assert!(fp_live_b.is_file(), "2-hour-old cached sibling feature unit must be kept");
        assert!(fp_live_base.is_file(), "origin_baseline cached sibling unit must be kept");
        assert!(!fp_stale.exists(), "10-day-old stale unit must be evicted");
        assert!(!build_stale.exists(), "stale matching build dir must be removed with its fingerprint");

        // Add a realistic earlier-built `deps/*.rmeta` artifact + `build/*/invoked.timestamp`
        // (from 5 minutes before `baseline`) so we verify `relocate` aligns ALL target files
        // uniformly to `baseline` and never leaves `build_script_build` newer than `deps/*.rmeta`.
        let rmeta_file = target.join("debug/deps/libhighs_sys-2222222222222222.rmeta");
        let build_invoked = build_live_b.join("invoked.timestamp");
        write_file_all(&rmeta_file, b"rmeta-bytes");
        write_file_all(&build_invoked, b"");
        let earlier = now - Duration::from_secs(360);
        fs::OpenOptions::new().write(true).open(&rmeta_file).unwrap().set_modified(earlier).unwrap();
        fs::OpenOptions::new().write(true).open(&build_invoked).unwrap().set_modified(earlier).unwrap();

        // Now verify CargoAdapter::relocate rewrites classic build/*/output & root-output,
        // drops stale CMakeCache.txt, and pins deps/*.rmeta uniformly to `baseline`.
        let baseline_secs = layr_core::now_unix() - 60;
        let rrep = CargoAdapter
            .relocate(&RelocateContext {
                old_root: Some(PathBuf::from(old_root)),
                new_root: new_root.clone(),
                cache_dir: target.clone(),
                cache_rel_path: "target".to_string(),
                baseline_mtime: baseline_secs,
            })
            .unwrap();
        assert!(rrep.rewritten_files >= 3);
        let new_prefix = new_root.to_string_lossy().to_string();
        let out_txt = fs::read_to_string(build_live_b.join("output")).unwrap();
        let root_out_txt = fs::read_to_string(build_live_b.join("root-output")).unwrap();
        assert!(out_txt.contains(&new_prefix) && !out_txt.contains(old_root));
        assert!(root_out_txt.contains(&new_prefix) && !root_out_txt.contains(old_root));
        assert!(
            !build_live_b.join("out/build/CMakeCache.txt").exists(),
            "stale CMakeCache.txt pointing at old_root must be removed on relocation"
        );
        let expected_ts = std::time::UNIX_EPOCH + Duration::from_secs(rrep.baseline_mtime.unwrap() as u64);
        let rmeta_ts = fs::metadata(&rmeta_file).unwrap().modified().unwrap();
        let out_ts = fs::metadata(build_live_b.join("output")).unwrap().modified().unwrap();
        let inv_ts = fs::metadata(&build_invoked).unwrap().modified().unwrap();
        assert_eq!(rmeta_ts, expected_ts, "deps/*.rmeta must be pinned to baseline");
        assert_eq!(out_ts, expected_ts, "build/*/output must be pinned to baseline");
        assert_eq!(inv_ts, expected_ts, "build/*/invoked.timestamp must be pinned to baseline");
        assert!(
            out_ts <= rmeta_ts && inv_ts <= rmeta_ts,
            "build_script_build output/timestamp must never be newer than deps/*.rmeta"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cargo_sweep_prunes_incremental_sessions_working_dirs_locks_and_stale_crate_hashes() {
        let dir = tmp_dir("cargo-sweep-incremental");
        let target = dir.join("target");
        fs::create_dir_all(&target).unwrap();

        let now = std::time::SystemTime::now();
        let baseline_secs = now
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs()
            .saturating_sub(8 * 86_400);
        let baseline_time = UNIX_EPOCH + Duration::from_secs(baseline_secs);
        let ten_days_ago = now - Duration::from_secs(10 * 86_400);
        let two_hours_ago = now - Duration::from_secs(2 * 3600);

        CacheOriginMeta {
            origin_root: Some("/old/ci/warm".to_string()),
            adapter: "cargo".to_string(),
            baseline_mtime: baseline_secs as i64,
            ..Default::default()
        }
        .save(&target)
        .unwrap();

        // Profile dir requires `.fingerprint` to be recognized by `find_cargo_profile_dirs`.
        let fp_live = target.join("debug/.fingerprint/my_crate-1111111111111111/lib-my_crate.json");
        write_file_all(&fp_live, b"{}");

        // 1. Live crate dir with 2 finalized sessions + 1 aborted `-working` dir + locks.
        let crate_live = target.join("debug/incremental/my_crate-2abcde1234567");
        let sess_old = crate_live.join("s-1700000001-oldhash-aaaa");
        let sess_new = crate_live.join("s-1700000002-newhash-bbbb");
        let sess_working = crate_live.join("s-1700000003-workhash-working");
        write_file_all(&sess_old.join("dep-graph.bin"), b"old-dep-graph-bytes");
        write_file_all(&sess_new.join("dep-graph.bin"), b"new-dep-graph-bytes");
        write_file_all(&sess_working.join("dep-graph.bin"), b"aborted-working");
        let lock_old = crate_live.join("s-1700000001-oldhash.lock");
        let lock_new_short = crate_live.join("s-1700000002-newhash.lock");
        let lock_new_full = crate_live.join("s-1700000002-newhash-bbbb.lock");
        let lock_orphan = crate_live.join("s-1600000000-orphan.lock");
        write_file_all(&lock_old, b"");
        write_file_all(&lock_new_short, b"");
        write_file_all(&lock_new_full, b"");
        write_file_all(&lock_orphan, b"");
        let _ = fs::OpenOptions::new()
            .write(true)
            .open(sess_old.join("dep-graph.bin"))
            .unwrap()
            .set_modified(two_hours_ago);
        let _ = fs::OpenOptions::new()
            .write(true)
            .open(sess_new.join("dep-graph.bin"))
            .unwrap()
            .set_modified(now);

        // 2. Sibling crate hash within 7 days (e.g. test target) -> kept.
        let crate_sibling = target.join("debug/incremental/my_crate-3bcdef2345678");
        let sib_sess = crate_sibling.join("s-1700000001-sibhash");
        write_file_all(&sib_sess.join("dep-graph.bin"), b"sibling-session");
        let _ = fs::OpenOptions::new()
            .write(true)
            .open(sib_sess.join("dep-graph.bin"))
            .unwrap()
            .set_modified(two_hours_ago);

        // 3. Sibling crate hash pinned at origin_baseline (older than 7d, cached hit) -> kept.
        let crate_baseline = target.join("debug/incremental/my_crate-4cdef03456789");
        let base_sess = crate_baseline.join("s-1700000000-basehash");
        write_file_all(&base_sess.join("dep-graph.bin"), b"baseline-session");
        let _ = fs::OpenOptions::new()
            .write(true)
            .open(base_sess.join("dep-graph.bin"))
            .unwrap()
            .set_modified(baseline_time);
        let _ = fs::File::open(&base_sess).and_then(|f| f.set_modified(baseline_time));

        // 4. Stale crate hash older than 7 days and not at origin_baseline -> evicted.
        let crate_stale = target.join("debug/incremental/my_crate-5def01456789a");
        let stale_sess = crate_stale.join("s-1600000000-stalehash");
        write_file_all(&stale_sess.join("dep-graph.bin"), b"stale-session");
        let _ = fs::OpenOptions::new()
            .write(true)
            .open(stale_sess.join("dep-graph.bin"))
            .unwrap()
            .set_modified(ten_days_ago);
        let _ = fs::File::open(&stale_sess).and_then(|f| f.set_modified(ten_days_ago));

        // 5. Orphaned crate dir with only a `-working` dir and stray lock -> removed completely.
        let crate_aborted = target.join("debug/incremental/aborted_crate-6ef01256789ab");
        write_file_all(
            &crate_aborted.join("s-1700000004-crash-working/query-cache.bin"),
            b"crash",
        );
        write_file_all(&crate_aborted.join("s-1700000004-crash.lock"), b"");

        let sweep = CargoAdapter.sweep(&target).unwrap();
        assert!(sweep.removed_files >= 5);
        assert!(sweep.freed_bytes > 0);

        assert!(sess_new.is_dir(), "newest finalized session must be kept");
        assert!(!sess_old.exists(), "older finalized session must be removed");
        assert!(!sess_working.exists(), "-working session dir must be removed");
        assert!(lock_new_short.is_file(), "short lock for newest session must be kept");
        assert!(lock_new_full.is_file(), "full lock for newest session must be kept");
        assert!(!lock_old.exists(), "old session lock must be removed");
        assert!(!lock_orphan.exists(), "orphan lock must be removed");

        assert!(sib_sess.is_dir(), "live sibling crate hash dir must be kept");
        assert!(base_sess.is_dir(), "origin_baseline sibling crate hash dir must be kept");
        assert!(!crate_stale.exists(), "10-day-old stale crate hash dir must be evicted");
        assert!(!crate_aborted.exists(), "empty aborted crate dir must be removed");

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn framework_direct_hits_revalidate_clang_search_order() {
        use std::os::unix::fs::symlink;
        if !std::process::Command::new("clang").arg("--version").output().is_ok_and(|o| o.status.success()) {
            return;
        }
        let home = tmp_dir("framework");
        let repo = Repo::init(&home, "app").unwrap();
        let log = home.join("clang.log");
        let wrapper = home.join("clang");
        fs::write(&wrapper, format!("#!/bin/sh\necho \"$*\" >> \"{}\"\nexec clang \"$@\"\n", log.display())).unwrap();
        fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
        let src = home.join("query.c");
        let obj = home.join("query.o");
        let dep = home.join("query.d");
        write_file_all(&src, b"#define HEADER <Foo/Code.h>\n#include HEADER\nint query(void) { return CODE; }\n");
        let args = |flags: &[&str], mode: &str| {
            let mut args = vec![wrapper.display().to_string(), "--target=arm64-apple-macos11".into()];
            for flag in flags {
                if flag.starts_with('-') {
                    args.push(flag.to_string());
                } else {
                    args.push(home.join(flag).display().to_string());
                }
            }
            args.extend([mode.into(), "-MF".into(), dep.display().to_string(),
                "-c".into(), src.display().to_string(), "-o".into(), obj.display().to_string()]);
            args
        };
        let build = |argv: &[String], direct: bool| {
            let count = || ActionCache::stats(&repo.db).unwrap().direct_hits;
            let before = count();
            fs::write(&log, "").unwrap();
            let _ = fs::remove_file(&obj);
            let _ = fs::remove_file(&dep);
            let result = ActionCache::exec_compiler_detailed(&repo.pool, &repo.db, argv).unwrap();
            assert_eq!(result.exit_code(), 0, "{argv:?}");
            let calls = fs::read_to_string(&log).unwrap();
            assert_eq!(count() - before, u64::from(direct), "{argv:?} {calls}");
            assert_eq!(calls.split_whitespace().any(|a| a == "-E" || a == "-c"), !direct, "{calls}");
            (fs::read(&obj).unwrap(), fs::read_to_string(&dep).unwrap())
        };
        let check = |argv: &[String], expected: &str| {
            let result = build(argv, false);
            assert!(result.1.contains(expected), "{:?}", result.1);
            assert_eq!(build(argv, true), result);
            result.0
        };

        let header = "Foo.framework/Headers/Code.h";
        for (i, flag) in ["-F", "-iframework", "-F", "-iframework"].iter().enumerate() {
            let first = format!("first{i}");
            let last = format!("last{i}");
            let joined = |name: &str| format!("{flag}{}", home.join(name).display());
            let argv = if i < 2 {
                args(&[flag, &first, flag, &last], "-MD")
            } else {
                args(&[&joined(&first), &joined(&last)], "-MD")
            };
            write_file_all(&home.join(&last).join(header), b"#define CODE 1\n");
            let old = check(&argv, &format!("{last}/{header}"));
            // Even *empty* bundles bind the framework and block lower search roots.
            fs::create_dir_all(home.join(&first).join("Foo.framework")).unwrap();
            let ctx = ActionExecCtx::from_current_process();
            let result = ActionCache::lookup_in_ctx(&repo.pool, &repo.db, &argv, &ctx, None).unwrap();
            assert!(matches!(result, ActionLookupOutcome::Passthrough { .. }));
            write_file_all(&home.join(&first).join(header), b"#define CODE 2\n");
            assert_ne!(old, check(&argv, &format!("{first}/{header}")));
        }

        let sdk = home.join("sdk/System/Library/Frameworks/Foo.framework");
        write_file_all(&sdk.join("PrivateHeaders/Code.h"), b"#define CODE 3\n");
        let argv = args(&["-isysroot", "sdk", "-I", "inc", "-F", "overlay"], "-MD");
        check(&argv, "PrivateHeaders/Code.h");
        write_file_all(&sdk.join("Headers/Code.h"), b"#define CODE 4\n");
        check(&argv, "Frameworks/Foo.framework/Headers/Code.h");
        let implicit = args(&["-isysroot", "sdk", "-I", "inc"], "-MD");
        check(&implicit, "Frameworks/Foo.framework/Headers/Code.h");
        write_file_all(&home.join("overlay").join(header), b"#define CODE 5\n");
        check(&argv, "overlay/Foo.framework");
        write_file_all(&home.join("inc/Foo/Code.h"), b"#define CODE 6\n");
        check(&argv, "inc/Foo/Code.h");
        check(&implicit, "inc/Foo/Code.h");
        let argv = args(&["-F", "earlier", "-I", "inc"], "-MD");
        check(&argv, "inc/Foo/Code.h");
        write_file_all(&home.join("earlier").join(header), b"#define CODE 7\n");
        check(&argv, "earlier/Foo.framework");

        let bundle = home.join("versions/Foo.framework");
        write_file_all(&bundle.join("Versions/A/Headers/Code.h"), b"#define CODE 8\n");
        write_file_all(&bundle.join("Versions/B/Headers/Code.h"), b"#define CODE 9\n");
        let link = bundle.join("Versions/Current");
        symlink("A", &link).unwrap();
        symlink("Versions/Current/Headers", bundle.join("Headers")).unwrap();
        let argv = args(&["-F", "versions"], "-MMD");
        let old = check(&argv, header);
        fs::remove_file(&link).unwrap();
        symlink("B", &link).unwrap();
        assert_ne!(old, check(&argv, header));
        fs::write(bundle.join(".system_framework"), []).unwrap();
        assert!(!build(&argv, false).1.contains("Code.h"));

        // A system header omitted from -MMD is still a cache input.
        let argv = args(&["-iframework", "overlay"], "-MMD");
        let old = check(&argv, "query.c");
        write_file_all(&home.join("overlay").join(header), b"#define CODE 10\n");
        assert_ne!(old, check(&argv, "query.c"));
        assert!(!build(&argv, true).1.contains("Code.h"));

        let alias = home.join("alias");
        fs::create_dir(home.join("empty")).unwrap();
        symlink("empty", &alias).unwrap();
        let dup = args(&["-F", "empty", "-F", "alias", "-F", "overlay"], "-MD");
        check(&dup, "overlay/Foo.framework");
        let mixed = args(&["-F", "alias", "-F", "overlay", "-iframework", "empty"], "-MD");
        let previous = build(&mixed, false);
        fs::remove_file(&alias).unwrap();
        symlink("earlier", &alias).unwrap();
        check(&dup, "alias/Foo.framework");
        assert_ne!(previous.0, build(&mixed, false).0);

        // A quoted include searches its includer's directory before -I.
        write_file_all(&home.join("local").join(header), b"#include \"sibling.h\"\n");
        write_file_all(&home.join("inc/sibling.h"), b"#define CODE 11\n");
        let nested = args(&["-F", "local", "-I", "inc"], "-MD");
        check(&nested, "inc/sibling.h");
        write_file_all(&home.join("local/Foo.framework/Headers/sibling.h"), b"#define CODE 12\n");
        check(&nested, "Headers/sibling.h");

        // Clang's presumed filename after #line is not the physical includer.
        let renamed = home.join("renamed/Foo.framework/Headers");
        let argv = args(&["-F", "renamed", "-I", "inc"], "-MD");
        write_file_all(&renamed.join("Code.h"), format!("#line 18 \"{}\"\n#include \"sibling.h\"\n", src.display()).as_bytes());
        let before = build(&argv, false);
        assert!(before.1.contains("inc/sibling.h"));
        write_file_all(&renamed.join("sibling.h"), b"#define CODE 13\n");
        let after = build(&argv, false);
        assert!(after.1.contains("Headers/sibling.h"));
        assert_ne!(before.0, after.0);

        // #import skips an already seen inode, even under a different name.
        let mut objc = args(&["-F", "imports"], "-MD");
        let source = src.with_extension("m");
        let source_index = objc.iter().position(|a| a == "-c").unwrap() + 1;
        objc[source_index] = source.display().to_string();
        write_file_all(&source, b"#import <Foo/A.h>\n#import <Foo/B.h>\nint query(void) { return CODE; }\n");
        let imports = home.join("imports/Foo.framework/Headers");
        let body = b"#ifdef CODE\n#undef CODE\n#define CODE 2\n#else\n#define CODE 1\n#endif\n";
        write_file_all(&imports.join("A.h"), body);
        write_file_all(&imports.join("B.h"), body);
        let before = check(&objc, "Foo.framework/Headers/A.h");
        fs::remove_file(imports.join("B.h")).unwrap();
        fs::hard_link(imports.join("A.h"), imports.join("B.h")).unwrap();
        assert_ne!(before, build(&objc, false).0);

        // Token pasting can hide __has_include from a literal scan.
        write_file_all(&src, b"#define PROBE(a,b) a ## b\n#if PROBE(__has_,include)(<Foo/Opt.h>)\n#include <Foo/Opt.h>\n#else\n#define CODE 1\n#endif\nint query(void) { return CODE; }\n");
        let before = build(&argv, false);
        write_file_all(&renamed.join("Opt.h"), b"#define CODE 14\n");
        assert_ne!(before.0, build(&argv, false).0);

        write_file_all(&src, b"#if __has_include(<Foo/Maybe.h>)\n#include <Foo/Maybe.h>\n#endif\n#include <Foo/Code.h>\n");
        build(&argv, false);
        build(&argv, false);
        fs::remove_dir_all(home).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn direct_mode_skips_preprocessor_on_repeat_hit_and_invalidates_on_header_edit() {
        let Some(real_cc) = ["clang", "cc", "gcc"].into_iter().find(|c| {
            std::process::Command::new(c)
                .arg("--version")
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false)
        }) else {
            return;
        };
        let home = tmp_dir("direct-mode-home");
        let work = tmp_dir("direct-mode-work");
        let repo = Repo::init(&home, "dm").unwrap();

        let log_file = work.join("cc.log");
        let wrapper = work.join("clang");
        let script = format!(
            "#!/bin/sh\necho \"$*\" >> \"{}\"\nexec {} \"$@\"\n",
            log_file.display(),
            real_cc
        );
        fs::write(&wrapper, script).unwrap();
        fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();

        let inc_dir = work.join("inc");
        let hdr = inc_dir.join("val.h");
        write_file_all(&hdr, b"#define VAL 41\n");
        let src = work.join("main.c");
        write_file_all(&src, b"#include \"val.h\"\nint get_val(void) { return VAL; }\n");
        let out = work.join("main.o");
        let dep = work.join("main.d");

        let args = vec![
            wrapper.to_string_lossy().to_string(),
            "-I".into(),
            inc_dir.to_string_lossy().to_string(),
            "-MD".into(),
            "-MF".into(),
            dep.to_string_lossy().to_string(),
            "-c".into(),
            src.to_string_lossy().to_string(),
            "-o".into(),
            out.to_string_lossy().to_string(),
        ];

        // 1st compile: Miss -> runs -E + -c and stores DirectManifest
        let r1 = ActionCache::exec_compiler_detailed(&repo.pool, &repo.db, &args).unwrap();
        assert!(matches!(r1, ActionExecOutcome::Miss { exit_code: 0, .. }));
        assert!(out.is_file());
        assert!(dep.is_file());
        let obj1 = fs::read(&out).unwrap();

        // Reset spy log and remove outputs to prove Direct Mode restores .o + .d WITHOUT invoking -E or -c!
        let _ = fs::remove_file(&log_file);
        let _ = fs::remove_file(&out);
        let _ = fs::remove_file(&dep);

        let r2 = ActionCache::exec_compiler_detailed(&repo.pool, &repo.db, &args).unwrap();
        assert!(matches!(r2, ActionExecOutcome::Hit { .. }));
        assert_eq!(fs::read(&out).unwrap(), obj1);
        let dep_txt = fs::read_to_string(&dep).unwrap();
        assert!(dep_txt.contains("val.h"), "direct hit must emit fresh depfile: {dep_txt}");
        let spy_log = fs::read_to_string(&log_file).unwrap_or_default();
        assert!(
            !spy_log.split_whitespace().any(|t| t == "-E"),
            "direct mode must skip preprocessor -E on repeat hit; spy log:\n{spy_log}"
        );
        assert!(
            !spy_log.split_whitespace().any(|t| t == "-c"),
            "direct mode must skip compiler -c on repeat hit; spy log:\n{spy_log}"
        );
        let st = ActionCache::stats(&repo.db).unwrap();
        assert_eq!(st.direct_hits, 1);
        assert_eq!(st.hits, 1);

        // Edit header -> Direct Mode MUST detect changed header BLAKE3 and recompile!
        write_file_all(&hdr, b"#define VAL 99\n");
        let _ = fs::remove_file(&log_file);
        let r3 = ActionCache::exec_compiler_detailed(&repo.pool, &repo.db, &args).unwrap();
        assert!(matches!(r3, ActionExecOutcome::Miss { exit_code: 0, .. }));
        let spy_log3 = fs::read_to_string(&log_file).unwrap_or_default();
        assert!(
            spy_log3.split_whitespace().any(|t| t == "-E"),
            "header edit must fall back to -E; spy log:\n{spy_log3}"
        );

        // Repeat after edit -> Direct Mode hits again without -E!
        let _ = fs::remove_file(&log_file);
        let r4 = ActionCache::exec_compiler_detailed(&repo.pool, &repo.db, &args).unwrap();
        assert!(matches!(r4, ActionExecOutcome::Hit { .. }));
        let spy_log4 = fs::read_to_string(&log_file).unwrap_or_default();
        assert!(
            !spy_log4.split_whitespace().any(|t| t == "-E"),
            "repeat hit after edit must use direct mode; spy log:\n{spy_log4}"
        );
        let st2 = ActionCache::stats(&repo.db).unwrap();
        assert_eq!(st2.direct_hits, 2);

        let _ = fs::remove_dir_all(&home);
        let _ = fs::remove_dir_all(&work);
    }

    #[test]
    fn rustc_action_cache_round_trip_dep_info_invalidation_and_incremental_passthrough() {
        let home = tmp_dir("rustc-action-cache");
        let work = tmp_dir("rustc-action-work");
        let repo = Repo::init(&home, "rsproj").unwrap();

        let src_dir = work.join("src");
        let out_dir = work.join("out");
        fs::create_dir_all(&out_dir).unwrap();

        let lib_rs = src_dir.join("lib.rs");
        let sub_rs = src_dir.join("sub.rs");
        let data_txt = src_dir.join("data.txt");
        write_file_all(&data_txt, b"hello-v1");
        write_file_all(
            &lib_rs,
            b"pub mod sub;\npub fn answer() -> (&'static str, u32) { (sub::DATA, sub::VALUE) }\n",
        );
        write_file_all(
            &sub_rs,
            b"pub const VALUE: u32 = 42;\npub const DATA: &str = include_str!(\"data.txt\");\n",
        );

        let args = vec![
            "rustc".to_string(),
            "--crate-name".to_string(),
            "demo_lib".to_string(),
            "--crate-type".to_string(),
            "rlib".to_string(),
            "--emit=dep-info,metadata,link".to_string(),
            "--out-dir".to_string(),
            out_dir.to_string_lossy().to_string(),
            lib_rs.to_string_lossy().to_string(),
        ];

        let out_rlib = out_dir.join("libdemo_lib.rlib");
        let out_rmeta = out_dir.join("libdemo_lib.rmeta");
        let out_d = out_dir.join("demo_lib.d");

        // 1st compile: Miss -> invokes rustc and produces .rlib, .rmeta, .d
        let r1 = RustcActionCache::exec_rustc_detailed(&repo.pool, &repo.db, &args).unwrap();
        assert!(
            matches!(r1, ActionExecOutcome::Miss { exit_code: 0, .. }),
            "expected Miss on 1st compile, got {r1:?}"
        );
        assert!(out_rlib.is_file(), "expected .rlib output");
        assert!(out_rmeta.is_file(), "expected .rmeta output");
        assert!(out_d.is_file(), "expected .d dep-info output");
        let rlib_v1 = fs::read(&out_rlib).unwrap();
        let rmeta_v1 = fs::read(&out_rmeta).unwrap();
        let d_v1 = fs::read(&out_d).unwrap();
        assert!(!rlib_v1.is_empty());
        assert!(!rmeta_v1.is_empty());
        assert!(!d_v1.is_empty());

        // Delete outputs -> 2nd compile: Hit -> restores byte-identical .rlib + .rmeta + .d!
        fs::remove_file(&out_rlib).unwrap();
        fs::remove_file(&out_rmeta).unwrap();
        fs::remove_file(&out_d).unwrap();

        let r2 = RustcActionCache::exec_rustc_detailed(&repo.pool, &repo.db, &args).unwrap();
        assert!(
            matches!(r2, ActionExecOutcome::Hit { .. }),
            "expected Hit on 2nd compile, got {r2:?}"
        );
        assert_eq!(fs::read(&out_rlib).unwrap(), rlib_v1);
        assert_eq!(fs::read(&out_rmeta).unwrap(), rmeta_v1);
        assert_eq!(fs::read(&out_d).unwrap(), d_v1);

        let st = RustcActionCache::stats(&repo.db).unwrap();
        assert_eq!(st.hits, 1);
        assert_eq!(st.misses, 1);
        assert_eq!(st.stored_entries, 1);
        assert!(st.stored_bytes > 0);
        // Must not pollute C/C++ ActionCache stats
        assert_eq!(ActionCache::stats(&repo.db).unwrap().stored_entries, 0);

        // Edit transitive module `sub.rs` -> 3rd compile MUST Miss!
        write_file_all(
            &sub_rs,
            b"pub const VALUE: u32 = 99;\npub const DATA: &str = include_str!(\"data.txt\");\n",
        );
        let r3 = RustcActionCache::exec_rustc_detailed(&repo.pool, &repo.db, &args).unwrap();
        assert!(
            matches!(r3, ActionExecOutcome::Miss { exit_code: 0, .. }),
            "editing transitive mod sub.rs must invalidate cache, got {r3:?}"
        );
        assert_ne!(
            fs::read(&out_rlib).unwrap(),
            rlib_v1,
            "recompiled .rlib after sub.rs edit must differ"
        );

        // Edit transitive `include_str!("data.txt")` file -> MUST Miss via `.d` manifest!
        write_file_all(&data_txt, b"hello-v2");
        let r4 = RustcActionCache::exec_rustc_detailed(&repo.pool, &repo.db, &args).unwrap();
        assert!(
            matches!(r4, ActionExecOutcome::Miss { exit_code: 0, .. }),
            "editing include_str! input must invalidate cache, got {r4:?}"
        );

        // Split-phase daemon API (`lookup_in_ctx` + `PreparedRustcMiss` serde round-trip + `store_prepared`)
        // with a distinct `CARGO_CFG_*` env var must miss, serialize/deserialize cleanly, store, then hit!
        let mut ctx_cfg = RustcExecCtx::from_current_process();
        ctx_cfg
            .env
            .insert("CARGO_CFG_LAYR_TEST_FLAG".to_string(), "enabled".to_string());
        let split_miss =
            RustcActionCache::lookup_in_ctx(&repo.pool, &repo.db, &args, &ctx_cfg, None).unwrap();
        let prepared = match split_miss {
            RustcLookupOutcome::Miss(p) => p,
            other => panic!("expected split-phase Miss for new CARGO_CFG_*, got {other:?}"),
        };
        let encoded_prep = serde_json::to_vec(&prepared).unwrap();
        let decoded_prep: PreparedRustcMiss = serde_json::from_slice(&encoded_prep).unwrap();
        let status = std::process::Command::new(&args[0])
            .args(&args[1..])
            .status()
            .unwrap();
        assert!(status.success());
        let stored =
            RustcActionCache::store_prepared(&repo.pool, &repo.db, &decoded_prep).unwrap();
        assert!(stored.is_some(), "store_prepared must persist LRC1 bundle");
        fs::remove_file(&out_rlib).unwrap();
        let split_hit =
            RustcActionCache::lookup_in_ctx(&repo.pool, &repo.db, &args, &ctx_cfg, None).unwrap();
        assert!(
            matches!(split_hit, RustcLookupOutcome::Hit { .. }),
            "expected split-phase Hit after store_prepared, got {split_hit:?}"
        );
        assert!(out_rlib.is_file());

        // Invocation with `-C incremental=...` MUST Passthrough!
        let inc_dir = work.join("inc");
        let mut inc_args = args.clone();
        inc_args.insert(1, "-C".to_string());
        inc_args.insert(2, format!("incremental={}", inc_dir.display()));
        let r_inc = RustcActionCache::exec_rustc_detailed(&repo.pool, &repo.db, &inc_args).unwrap();
        assert!(
            matches!(r_inc, ActionExecOutcome::Passthrough { exit_code: 0 }),
            "incremental build must pass through, got {r_inc:?}"
        );

        // Probe flags (`-vV`, `--print`) and `--test` without `--out-dir` MUST Passthrough!
        let r_vv = RustcActionCache::exec_rustc_detailed(
            &repo.pool,
            &repo.db,
            &["rustc".to_string(), "-vV".to_string()],
        )
        .unwrap();
        assert!(matches!(r_vv, ActionExecOutcome::Passthrough { exit_code: 0 }));

        let r_print = RustcActionCache::exec_rustc_detailed(
            &repo.pool,
            &repo.db,
            &["rustc".to_string(), "--print".to_string(), "cfg".to_string()],
        )
        .unwrap();
        assert!(matches!(r_print, ActionExecOutcome::Passthrough { exit_code: 0 }));

        // Missing `--extern` path MUST Passthrough during `lookup_in_ctx`!
        let mut bad_extern = args.clone();
        bad_extern.insert(1, "--extern".to_string());
        bad_extern.insert(2, format!("ghost={}", work.join("does_not_exist.rlib").display()));
        let ctx = RustcExecCtx::from_current_process();
        let bad_ext_out =
            RustcActionCache::lookup_in_ctx(&repo.pool, &repo.db, &bad_extern, &ctx, None).unwrap();
        assert!(matches!(bad_ext_out, RustcLookupOutcome::Passthrough));

        // `--test` without `--out-dir` MUST Passthrough during `lookup_in_ctx`!
        let test_no_outdir = vec![
            "rustc".to_string(),
            "--crate-name".to_string(),
            "demo_test".to_string(),
            "--test".to_string(),
            "--emit=dep-info,link".to_string(),
            "-o".to_string(),
            work.join("demo_test_bin").to_string_lossy().to_string(),
            lib_rs.to_string_lossy().to_string(),
        ];
        let test_pt =
            RustcActionCache::lookup_in_ctx(&repo.pool, &repo.db, &test_no_outdir, &ctx, None)
                .unwrap();
        assert!(matches!(test_pt, RustcLookupOutcome::Passthrough));

        let st_final = RustcActionCache::stats(&repo.db).unwrap();
        assert_eq!(st_final.hits, 2);
        assert_eq!(st_final.misses, 4);
        assert_eq!(st_final.stored_entries, 4);
        assert!(st_final.passthroughs >= 5);

        RustcActionCache::zero_stats(&repo.db).unwrap();
        let st_zero = RustcActionCache::stats(&repo.db).unwrap();
        assert_eq!(st_zero.hits, 0);
        assert_eq!(st_zero.misses, 0);
        assert_eq!(st_zero.passthroughs, 0);
        assert_eq!(st_zero.stored_entries, 4);

        let _ = fs::remove_dir_all(&home);
        let _ = fs::remove_dir_all(&work);
    }

    #[test]
    fn rustc_action_cache_extern_invalidation_and_remote_read_write_through() {
        use std::collections::HashMap;
        use std::sync::Mutex;

        struct MemRemote {
            store: Mutex<HashMap<String, (layr_objects::ObjectId, Vec<u8>)>>,
        }
        impl ActionCacheRemote for MemRemote {
            fn get_action(&self, key: &str) -> RemoteActionGet {
                let guard = self.store.lock().unwrap();
                match guard.get(key) {
                    Some((oid, bytes)) => RemoteActionGet::Hit(*oid, bytes.clone()),
                    None => RemoteActionGet::Miss,
                }
            }
            fn put_action(&self, key: &str, oid: &layr_objects::ObjectId, payload: &[u8]) -> bool {
                self.store
                    .lock()
                    .unwrap()
                    .insert(key.to_string(), (*oid, payload.to_vec()));
                true
            }
        }

        let home = tmp_dir("rustc-extern-home");
        let work = tmp_dir("rustc-extern-work");
        let repo = Repo::init(&home, "rsext").unwrap();
        let out_dir = work.join("out");
        fs::create_dir_all(&out_dir).unwrap();

        let dep_rs = work.join("dep.rs");
        let app_rs = work.join("app.rs");
        write_file_all(&dep_rs, b"pub fn magic() -> u32 { 7 }\n");
        write_file_all(&app_rs, b"pub fn doubled() -> u32 { dep::magic() * 2 }\n");

        // Compile upstream crate `dep`
        let dep_args = vec![
            "rustc".to_string(),
            "--crate-name".to_string(),
            "dep".to_string(),
            "--crate-type".to_string(),
            "rlib".to_string(),
            "--emit=dep-info,metadata,link".to_string(),
            "--out-dir".to_string(),
            out_dir.to_string_lossy().to_string(),
            dep_rs.to_string_lossy().to_string(),
        ];
        assert_eq!(RustcActionCache::exec_rustc(&repo.pool, &repo.db, &dep_args), 0);
        let dep_rlib = out_dir.join("libdep.rlib");
        assert!(dep_rlib.is_file());

        // Compile downstream crate `app` with `--extern dep=...` + remote write-through
        let remote = MemRemote { store: Mutex::new(HashMap::new()) };
        let app_args = vec![
            "rustc".to_string(),
            "--crate-name".to_string(),
            "app".to_string(),
            "--crate-type".to_string(),
            "rlib".to_string(),
            "--edition=2021".to_string(),
            "--emit=dep-info,metadata,link".to_string(),
            "--extern".to_string(),
            format!("dep={}", dep_rlib.display()),
            "--out-dir".to_string(),
            out_dir.to_string_lossy().to_string(),
            app_rs.to_string_lossy().to_string(),
        ];
        let a1 = RustcActionCache::exec_rustc_detailed_with_remote(
            &repo.pool,
            &repo.db,
            &app_args,
            Some(&remote),
        )
        .unwrap();
        let app_key = match a1 {
            ActionExecOutcome::Miss { key, exit_code: 0, .. } => key,
            other => panic!("expected Miss for app, got {other:?}"),
        };
        assert!(remote.store.lock().unwrap().contains_key(&app_key));

        // Evict local `rc:` row for `app` (keeping `rdm:` manifest) and delete outputs ->
        // next compile must hit via remote read-through and increment `remote_hits`!
        let app_rlib = out_dir.join("libapp.rlib");
        let app_rlib_bytes = fs::read(&app_rlib).unwrap();
        fs::remove_file(&app_rlib).unwrap();
        repo.db
            .write(|tx| {
                tx.execute("DELETE FROM action_cache WHERE key = ?1", params![&app_key])?;
                Ok(())
            })
            .unwrap();
        let a2 = RustcActionCache::exec_rustc_detailed_with_remote(
            &repo.pool,
            &repo.db,
            &app_args,
            Some(&remote),
        )
        .unwrap();
        assert!(matches!(a2, ActionExecOutcome::Hit { .. }));
        assert_eq!(fs::read(&app_rlib).unwrap(), app_rlib_bytes);
        assert_eq!(RustcActionCache::stats(&repo.db).unwrap().remote_hits, 1);

        // Cold ephemeral CI runner test: brand-new empty Repo (no local `rdm:` manifest AND no
        // local `rc:` blob) MUST discover `rdm:` from remote and restore `app` with ZERO rustc run!
        let cold_home = tmp_dir("rustc-cold-runner-home");
        let cold_repo = layr_core::Repo::init(&cold_home, "demo-cold").unwrap();
        fs::remove_file(&app_rlib).unwrap();
        let cold_hit = RustcActionCache::exec_rustc_detailed_with_remote(
            &cold_repo.pool,
            &cold_repo.db,
            &app_args,
            Some(&remote),
        )
        .unwrap();
        assert!(
            matches!(cold_hit, ActionExecOutcome::Hit { .. }),
            "cold runner with empty SQLite must hit remote rdm:+rc:, got {cold_hit:?}"
        );
        assert_eq!(fs::read(&app_rlib).unwrap(), app_rlib_bytes);
        assert_eq!(RustcActionCache::stats(&cold_repo.db).unwrap().remote_hits, 1);
        let _ = fs::remove_dir_all(&cold_home);

        // Rebuild upstream `dep` with different body -> `--extern` BLAKE3 changes -> `app` MUST Miss!
        write_file_all(&dep_rs, b"pub fn magic() -> u32 { 123 }\n");
        assert_eq!(RustcActionCache::exec_rustc(&repo.pool, &repo.db, &dep_args), 0);
        let a3 = RustcActionCache::exec_rustc_detailed_with_remote(
            &repo.pool,
            &repo.db,
            &app_args,
            Some(&remote),
        )
        .unwrap();
        assert!(
            matches!(a3, ActionExecOutcome::Miss { exit_code: 0, .. }),
            "upstream --extern .rlib edit must invalidate downstream crate, got {a3:?}"
        );

        let _ = fs::remove_dir_all(&home);
        let _ = fs::remove_dir_all(&work);
    }

    #[cfg(unix)]
    #[test]
    fn action_cache_pgo_profile_use_caches_normalizes_path_and_invalidates() {
        use std::os::unix::fs::PermissionsExt;

        let home = tmp_dir("pgo-action-cache");
        let work = tmp_dir("pgo-action-work");
        let repo = Repo::init(&home, "pgoproj").unwrap();

        let bin_dir = work.join("bin");
        fs::create_dir_all(&bin_dir).unwrap();
        let fake_clang = bin_dir.join("clang");
        let spy_log = work.join("spy.log");

        // Fake clang that checks `-E` never sees `-fprofile-*`, writes `.d` on `-E`,
        // and embeds the profile file's content into `.o` on `-c`.
        let script = format!(
            "#!/bin/sh\n\
             echo \"$*\" >> \"{}\"\n\
             mode=\"\"\n\
             out=\"\"\n\
             mf=\"\"\n\
             prof=\"\"\n\
             src=\"\"\n\
             prev=\"\"\n\
             for a in \"$@\"; do\n\
               if [ \"$a\" = \"--version\" ]; then echo \"clang version 23.0.0-pgo-test\"; exit 0; fi\n\
               if [ \"$prev\" = \"-o\" ]; then out=\"$a\"; prev=\"\"; continue; fi\n\
               if [ \"$prev\" = \"-MF\" ]; then mf=\"$a\"; prev=\"\"; continue; fi\n\
               if [ \"$prev\" = \"-MQ\" ] || [ \"$prev\" = \"-MT\" ]; then prev=\"\"; continue; fi\n\
               case \"$a\" in\n\
                 -E) mode=E ;;\n\
                 -c) mode=C ;;\n\
                 -o|-MF|-MQ|-MT) prev=\"$a\" ;;\n\
                 -fprofile-use=*|-fprofile-instr-use=*|-fprofile-sample-use=*)\n\
                   prof=\"${{a#*=}}\"\n\
                   if [ \"$mode\" = \"E\" ]; then echo \"unexpected profile flag in -E\" >&2; exit 9; fi\n\
                   ;;\n\
                 -*) ;;\n\
                 *) src=\"$a\" ;;\n\
               esac\n\
             done\n\
             if [ \"$mode\" = \"E\" ]; then\n\
               if [ -n \"$mf\" ]; then printf 'out.o: %s\\n' \"$src\" > \"$mf\"; fi\n\
               cat \"$src\"\n\
               exit 0\n\
             fi\n\
             if [ \"$mode\" = \"C\" ]; then\n\
               prof_data=\"\"\n\
               if [ -n \"$prof\" ] && [ -f \"$prof\" ]; then prof_data=$(cat \"$prof\"); fi\n\
               printf 'OBJ:%s:%s' \"$(cat \"$src\")\" \"$prof_data\" > \"$out\"\n\
               exit 0\n\
             fi\n\
             exit 0\n",
            spy_log.display()
        );
        fs::write(&fake_clang, script).unwrap();
        let mut perms = fs::metadata(&fake_clang).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&fake_clang, perms).unwrap();

        let src = work.join("unit.cc");
        write_file_all(&src, b"int f() { return 42; }\n");
        let prof_a = work.join("pgo-a/chrome.profdata");
        let prof_b = work.join("pgo-b/nested/other.profdata");
        write_file_all(&prof_a, b"PROFDATA-V1");
        write_file_all(&prof_b, b"PROFDATA-V1");
        let out = work.join("unit.o");
        let dep = work.join("unit.d");

        let make_args = |flag: String| -> Vec<String> {
            vec![
                fake_clang.to_string_lossy().to_string(),
                flag,
                "-MMD".into(),
                "-MF".into(),
                dep.to_string_lossy().to_string(),
                "-c".into(),
                src.to_string_lossy().to_string(),
                "-o".into(),
                out.to_string_lossy().to_string(),
            ]
        };

        // 1. First compile with -fprofile-use=<prof_a>: Miss -> caches .o + DirectManifest
        let args_a = make_args(format!("-fprofile-use={}", prof_a.display()));
        let r1 = ActionCache::exec_compiler_detailed(&repo.pool, &repo.db, &args_a).unwrap();
        assert!(matches!(r1, ActionExecOutcome::Miss { exit_code: 0, .. }), "got {r1:?}");
        let obj_v1 = fs::read(&out).unwrap();
        assert!(String::from_utf8_lossy(&obj_v1).contains("PROFDATA-V1"));

        // 2. Repeat with same -fprofile-use=<prof_a>: Direct Mode Hit (zero -E / -c)
        let _ = fs::remove_file(&spy_log);
        let _ = fs::remove_file(&out);
        let r2 = ActionCache::exec_compiler_detailed(&repo.pool, &repo.db, &args_a).unwrap();
        assert!(matches!(r2, ActionExecOutcome::Hit { .. }), "got {r2:?}");
        assert_eq!(fs::read(&out).unwrap(), obj_v1);
        assert_eq!(ActionCache::stats(&repo.db).unwrap().direct_hits, 1);

        // 3. Different path `prof_b` with IDENTICAL content -> normalized by BLAKE3 -> Hit!
        let _ = fs::remove_file(&out);
        let args_b = make_args(format!("-fprofile-use={}", prof_b.display()));
        let r3 = ActionCache::exec_compiler_detailed(&repo.pool, &repo.db, &args_b).unwrap();
        assert!(
            matches!(r3, ActionExecOutcome::Hit { .. }),
            "identical profdata at another path must hit cache, got {r3:?}"
        );
        assert_eq!(fs::read(&out).unwrap(), obj_v1);

        // 3b. With `-grecord-command-line`, identical profdata at a DIFFERENT path must NOT share
        //     a cache key because Clang embeds the raw flag spelling into `DICompileUnit.flags`.
        let mut rec_a = make_args(format!("-fprofile-use={}", prof_a.display()));
        rec_a.insert(1, "-grecord-command-line".into());
        let mut rec_b = make_args(format!("-fprofile-use={}", prof_b.display()));
        rec_b.insert(1, "-grecord-command-line".into());
        let rr1 = ActionCache::exec_compiler_detailed(&repo.pool, &repo.db, &rec_a).unwrap();
        assert!(matches!(rr1, ActionExecOutcome::Miss { exit_code: 0, .. }));
        let rr2 = ActionCache::exec_compiler_detailed(&repo.pool, &repo.db, &rec_a).unwrap();
        assert!(matches!(rr2, ActionExecOutcome::Hit { .. }));
        let rr3 = ActionCache::exec_compiler_detailed(&repo.pool, &repo.db, &rec_b).unwrap();
        assert!(
            matches!(rr3, ActionExecOutcome::Miss { exit_code: 0, .. }),
            "-grecord-command-line with different profile path must miss, got {rr3:?}"
        );

        // `-frecord-gcc-switches` (even paired with `-gno-record-command-line`) must also
        // preserve profile path spelling.
        let mut frec_a = make_args(format!("-fprofile-use={}", prof_a.display()));
        frec_a.insert(1, "-frecord-gcc-switches".into());
        frec_a.insert(2, "-gno-record-command-line".into());
        let mut frec_b = make_args(format!("-fprofile-use={}", prof_b.display()));
        frec_b.insert(1, "-frecord-gcc-switches".into());
        frec_b.insert(2, "-gno-record-command-line".into());
        let fr1 = ActionCache::exec_compiler_detailed(&repo.pool, &repo.db, &frec_a).unwrap();
        assert!(matches!(fr1, ActionExecOutcome::Miss { exit_code: 0, .. }));
        let fr2 = ActionCache::exec_compiler_detailed(&repo.pool, &repo.db, &frec_b).unwrap();
        assert!(
            matches!(fr2, ActionExecOutcome::Miss { exit_code: 0, .. }),
            "-frecord-gcc-switches with different profile path must miss, got {fr2:?}"
        );

        // 4. Edit `prof_a` content (even inside 1s racy window) -> MUST Miss & recompile!
        write_file_all(&prof_a, b"PROFDATA-V2");
        let r4 = ActionCache::exec_compiler_detailed(&repo.pool, &repo.db, &args_a).unwrap();
        assert!(
            matches!(r4, ActionExecOutcome::Miss { exit_code: 0, .. }),
            "edited profdata must invalidate cache, got {r4:?}"
        );
        let obj_v2 = fs::read(&out).unwrap();
        assert!(String::from_utf8_lossy(&obj_v2).contains("PROFDATA-V2"));
        assert_ne!(obj_v1, obj_v2);

        // 4b. Aged profile memo (`profile_digests.json`) + preserved-mtime equal-length in-place
        //     overwrite: wait past the 1s racy window so the disk memo is populated, then overwrite
        //     in-place with same byte length and restore the old mtime; ctime change MUST invalidate!
        let prof_aged = work.join("pgo-aged/aged.profdata");
        write_file_all(&prof_aged, b"AGED-PROF-1");
        let old_mtime = fs::metadata(&prof_aged).unwrap().modified().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(2100));
        let args_aged = make_args(format!("-fprofile-use={}", prof_aged.display()));
        let ra1 = ActionCache::exec_compiler_detailed(&repo.pool, &repo.db, &args_aged).unwrap();
        assert!(matches!(ra1, ActionExecOutcome::Miss { exit_code: 0, .. }));
        assert!(
            repo.db.path().with_file_name("profile_digests.json").is_file(),
            "aged profdata must populate profile_digests.json memo"
        );
        let ra2 = ActionCache::exec_compiler_detailed(&repo.pool, &repo.db, &args_aged).unwrap();
        assert!(matches!(ra2, ActionExecOutcome::Hit { .. }));
        // Equal-length in-place overwrite preserving dev/ino/size/mtime (kernel updates ctime).
        {
            use std::io::Write;
            let mut f = fs::OpenOptions::new().write(true).open(&prof_aged).unwrap();
            f.write_all(b"AGED-PROF-9").unwrap();
            f.sync_all().unwrap();
            f.set_modified(old_mtime).unwrap();
        }
        let ra3 = ActionCache::exec_compiler_detailed(&repo.pool, &repo.db, &args_aged).unwrap();
        assert!(
            matches!(ra3, ActionExecOutcome::Miss { exit_code: 0, .. }),
            "equal-length in-place profdata edit with restored mtime must invalidate via ctime, got {ra3:?}"
        );
        assert!(String::from_utf8_lossy(&fs::read(&out).unwrap()).contains("AGED-PROF-9"));

        // 5. `-fprofile-instr-use=` and `-fprofile-sample-use=` are also cacheable
        let args_instr = make_args(format!("-fprofile-instr-use={}", prof_a.display()));
        let ri1 = ActionCache::exec_compiler_detailed(&repo.pool, &repo.db, &args_instr).unwrap();
        assert!(matches!(ri1, ActionExecOutcome::Miss { exit_code: 0, .. }));
        let ri2 = ActionCache::exec_compiler_detailed(&repo.pool, &repo.db, &args_instr).unwrap();
        assert!(matches!(ri2, ActionExecOutcome::Hit { .. }));

        let args_sample = make_args(format!("-fprofile-sample-use={}", prof_a.display()));
        let rs1 = ActionCache::exec_compiler_detailed(&repo.pool, &repo.db, &args_sample).unwrap();
        assert!(matches!(rs1, ActionExecOutcome::Miss { exit_code: 0, .. }));
        let rs2 = ActionCache::exec_compiler_detailed(&repo.pool, &repo.db, &args_sample).unwrap();
        assert!(matches!(rs2, ActionExecOutcome::Hit { .. }));

        // 6. Non-cacheable profile flags MUST stay Passthrough:
        //    - directory (GCC .gcda dir)
        //    - missing file
        //    - bare `-fprofile-use`
        //    - `-fprofile-generate`, `-fprofile-instr-generate`, `-fprofile-arcs`
        let gcda_dir = work.join("gcda-dir");
        fs::create_dir_all(&gcda_dir).unwrap();
        for pt_flag in [
            format!("-fprofile-use={}", gcda_dir.display()),
            format!("-fprofile-use={}", work.join("missing.profdata").display()),
            "-fprofile-use".to_string(),
            "-fprofile-generate".to_string(),
            "-fprofile-instr-generate".to_string(),
            "-fprofile-arcs".to_string(),
        ] {
            let pt_args = make_args(pt_flag.clone());
            let r_pt = ActionCache::exec_compiler_detailed(&repo.pool, &repo.db, &pt_args).unwrap();
            assert!(
                matches!(r_pt, ActionExecOutcome::Passthrough { .. }),
                "flag '{pt_flag}' must passthrough, got {r_pt:?}"
            );
        }

        let _ = fs::remove_dir_all(&home);
        let _ = fs::remove_dir_all(&work);
    }

        #[test]
    fn eviction_after_save_is_opt_in_and_skips_trees_in_use() {
        let home = tmp_dir("evict-after-save");
        let repo = Repo::init(&home, "evict").unwrap();
        let src = home.join("build_out");
        let platform = PlatformKey::current("rustc-evict-test");
        let now = layr_core::now_unix();
        let mut recs = Vec::new();
        // Entry 0 and 1 are old, entry 2 was used 5 minutes ago, entry 3 is the save.
        for (i, used) in [now - 7200, now - 3600, now - 300, now].into_iter().enumerate() {
            write_file_all(&src.join("artifact.bin"), &vec![b'A' + i as u8; 1000]);
            let commit = format!("{:040x}", i + 1);
            let rec = CacheManager::save_cache(&repo, &commit, "target", &src, "none", &platform).unwrap();
            repo.db.write(|tx| {
                tx.execute("UPDATE cache_entries SET created_at = ?1, last_used_at = ?1 WHERE commit_oid = ?2", params![used, commit])?;
                Ok(())
            }).unwrap();
            recs.push(rec);
        }
        // Another cache name is never touched.
        CacheManager::save_cache(&repo, &format!("{:040x}", 9), "other", &src, "none", &platform).unwrap();
        let saved = &recs[3];
        let count = |name: &str| repo.db.read(|c| Ok(c.query_row(
            "SELECT COUNT(*) FROM cache_entries WHERE cache_name = ?1", params![name], |r| r.get::<_, i64>(0))?)).unwrap();

        // Unset limits: nothing happens.
        let none = CacheManager::evict_after_save(&repo, saved, None, None).unwrap();
        assert!(none.evicted.is_empty());
        assert_eq!(count("target"), 4);

        // Entry 1's tree is unpacked and a restore holds it.
        let tree1 = recs[1].tree_id.to_hex();
        ensure_unpacked_tree(&repo, &recs[1].tree_id).unwrap();
        let lease = lock_unpacked_shared(&repo, &tree1).unwrap();

        // history = 1 keeps the save and the entry used 5 minutes ago.
        let ev = CacheManager::evict_after_save(&repo, saved, Some(1), None).unwrap();
        let mut gone: Vec<_> = ev.evicted.iter().map(|e| (e.commit_oid.clone(), e.reason)).collect();
        gone.sort();
        assert_eq!(gone, [(format!("{:040x}", 1), "history"), (format!("{:040x}", 2), "history")]);
        assert_eq!(ev.in_use_skipped, [format!("_unpacked/{tree1}")]);
        assert!(repo.project_dir.join("caches/_unpacked").join(&tree1).is_dir());
        assert_eq!(count("target"), 2);
        assert_eq!(count("other"), 1);

        // `cache gc` also skips a tree in use, and removes it once the restore ends.
        let gc = CacheManager::evict_lru(&repo, 10, u64::MAX).unwrap();
        assert_eq!(gc.in_use_skipped, [format!("_unpacked/{tree1}")]);
        drop(lease);
        // A process that another test thread spawns at this moment holds a copy of the
        // lock until its exec. That only delays the removal, so retry briefly.
        let mut gc = CacheManager::evict_lru(&repo, 10, u64::MAX).unwrap();
        for _ in 0..200 {
            if gc.in_use_skipped.is_empty() { break; }
            std::thread::sleep(std::time::Duration::from_millis(10));
            gc = CacheManager::evict_lru(&repo, 10, u64::MAX).unwrap();
        }
        assert!(gc.in_use_skipped.is_empty());
        assert!(!repo.project_dir.join("caches/_unpacked").join(&tree1).exists());

        // limit_gb = 0 still keeps the save and the recently used entry.
        let ev = CacheManager::evict_after_save(&repo, saved, None, Some(0)).unwrap();
        assert!(ev.evicted.is_empty(), "{ev:?}");
        repo.db.write(|tx| {
            tx.execute("UPDATE cache_entries SET last_used_at = ?1 WHERE commit_oid = ?2", params![now - 3600, recs[2].commit_oid])?;
            Ok(())
        }).unwrap();
        let ev = CacheManager::evict_after_save(&repo, saved, None, Some(0)).unwrap();
        assert_eq!(ev.evicted.len(), 1);
        assert_eq!(ev.evicted[0].reason, "limit_gb");
        assert_eq!(ev.freed_bytes, recs[2].bytes);
        assert_eq!(count("target"), 1);
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn line_delete_and_gc_clean_orphaned_cache_dirs() {
        let home = tmp_dir("orphan-cache-gc");
        let repo = Repo::init(&home, "gcproj").unwrap();

        // Create an ephemeral line with a materialized cache dir, then delete the line.
        repo.line_new("ephemeral", None, None).unwrap();
        let eph_cache = repo.project_dir.join("caches/ephemeral/target");
        write_file_all(&eph_cache.join("artifact.bin"), b"1234567890");
        assert!(repo.project_dir.join("caches/ephemeral").is_dir());

        repo.line_delete("ephemeral", false).unwrap();
        assert!(
            !repo.project_dir.join("caches/ephemeral").exists(),
            "line_delete must remove caches/<line> immediately"
        );

        // Keep one active line + create orphaned dirs: stale closed line, crashed run, active run,
        // live _unpacked tree, and stale _unpacked/.tmp-* staging dir.
        repo.line_new("keep-me", None, None).unwrap();
        write_file_all(
            &repo.project_dir.join("caches/keep-me/target/live.o"),
            b"live",
        );
        write_file_all(
            &repo.project_dir.join("caches/stale-closed/target/old.o"),
            b"old-closed-bytes",
        );
        write_file_all(
            &repo.project_dir.join("caches/run-crashed/target/crash.o"),
            b"crashed-run-bytes",
        );
        fs::create_dir_all(repo.project_dir.join("runs/run-active")).unwrap();
        write_file_all(
            &repo.project_dir.join("caches/run-active/target/active.o"),
            b"active-run-bytes",
        );
        write_file_all(
            &repo.project_dir.join("caches/_unpacked/deadbeef/file.o"),
            b"unpacked-live",
        );
        write_file_all(
            &repo.project_dir.join("caches/_unpacked/.tmp-abandoned/file.o"),
            b"tmp-abandoned",
        );

        // With a large grace window, freshly created orphans are preserved.
        let rep_grace =
            CacheManager::clean_orphaned_cache_dirs(&repo, std::time::Duration::from_secs(3600))
                .unwrap();
        assert_eq!(rep_grace.removed_dirs, 0);
        assert!(repo.project_dir.join("caches/stale-closed").is_dir());
        assert!(repo.project_dir.join("caches/run-crashed").is_dir());

        // With Duration::ZERO, orphaned dirs are swept while active ones AND _unpacked/.tmp-*
        // staging dirs survive (staging dirs have no shared GC lease).
        let rep =
            CacheManager::clean_orphaned_cache_dirs(&repo, std::time::Duration::ZERO).unwrap();
        assert_eq!(rep.removed_dirs, 1);
        assert!(rep.freed_bytes > 0);
        assert!(!repo.project_dir.join("caches/stale-closed").exists());
        // Run state is removed only by the run-state sweep, which also checks the run lock.
        assert!(repo.project_dir.join("caches/run-crashed").is_dir());
        let runs = repo.sweep_orphan_run_state(std::time::Duration::ZERO, false).unwrap();
        assert_eq!(runs.removed.iter().map(|r| r.path.as_str()).collect::<Vec<_>>(), ["caches/run-crashed"]);
        assert!(!repo.project_dir.join("caches/run-crashed").exists());
        assert!(repo.project_dir.join("caches/_unpacked/.tmp-abandoned/file.o").is_file());
        assert!(repo.project_dir.join("caches/keep-me/target/live.o").is_file());
        assert!(repo.project_dir.join("caches/run-active/target/active.o").is_file());
        assert!(repo.project_dir.join("caches/_unpacked/deadbeef/file.o").is_file());

        // Old releases could leave shared links in deeply nested directories.
        // Both `line_delete` (for unmarked legacy caches) and GC must protect such links.
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            repo.line_new("parent-src", None, None).unwrap();
            let child = repo.line_fork("parent-src", "child-fork").unwrap();
            let parent_cache = repo.project_dir.join("caches/parent-src/target");
            write_file_all(&parent_cache.join("shared.o"), b"shared-artifact");
            let deep_dir = Path::new(&child.path).join("target/a/b/c/d/e");
            fs::create_dir_all(&deep_dir).unwrap();
            symlink(&parent_cache, deep_dir.join("nested-cache")).unwrap();

            repo.line_delete("parent-src", true).unwrap();
            assert!(
                parent_cache.join("shared.o").is_file(),
                "closing parent-src must NOT delete unmarked legacy caches/parent-src while child-fork symlinks into it"
            );
            let rep_ref =
                CacheManager::clean_orphaned_cache_dirs(&repo, std::time::Duration::ZERO).unwrap();
            assert_eq!(rep_ref.removed_dirs, 0);
            assert!(parent_cache.join("shared.o").is_file());

            // Once child-fork is also closed, GC cleans up the now-unreferenced caches/parent-src.
            repo.line_delete("child-fork", true).unwrap();
            let rep_after =
                CacheManager::clean_orphaned_cache_dirs(&repo, std::time::Duration::ZERO).unwrap();
            assert_eq!(rep_after.removed_dirs, 1);
            assert!(!repo.project_dir.join("caches/parent-src").exists());

            // Discovery failure must fail closed: if `lines/` cannot be read, GC returns Err and
            // does not delete any cache directory.
            use std::os::unix::fs::PermissionsExt;
            let unref_cache = repo.project_dir.join("caches/should-survive-on-err/a.o");
            write_file_all(&unref_cache, b"keep-on-discovery-error");
            let lines_dir = repo.project_dir.join("lines");
            let orig_mode = fs::metadata(&lines_dir).unwrap().permissions().mode();
            fs::set_permissions(&lines_dir, fs::Permissions::from_mode(0o000)).unwrap();
            let gc_err = CacheManager::clean_orphaned_cache_dirs(&repo, std::time::Duration::ZERO);
            fs::set_permissions(&lines_dir, fs::Permissions::from_mode(orig_mode)).unwrap();
            assert!(gc_err.is_err(), "unreadable lines/ must fail closed, got {gc_err:?}");
            assert!(unref_cache.is_file());
            let rep_recover =
                CacheManager::clean_orphaned_cache_dirs(&repo, std::time::Duration::ZERO).unwrap();
            assert_eq!(rep_recover.removed_dirs, 1);
        }

        // Symlinked `caches` root containment: must NEVER delete directories outside project_dir.
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let home_esc = tmp_dir("orphan-cache-escape");
            let outside = tmp_dir("orphan-cache-outside");
            let repo_esc = Repo::init(&home_esc, "escproj").unwrap();
            write_file_all(&outside.join("victim/precious.txt"), b"do-not-delete");
            write_file_all(&outside.join("ephemeral/precious.txt"), b"do-not-delete");
            fs::remove_dir_all(repo_esc.project_dir.join("caches")).unwrap();
            symlink(&outside, repo_esc.project_dir.join("caches")).unwrap();

            repo_esc.line_new("ephemeral", None, None).unwrap();
            repo_esc.line_delete("ephemeral", false).unwrap();
            let rep_esc =
                CacheManager::clean_orphaned_cache_dirs(&repo_esc, std::time::Duration::ZERO)
                    .unwrap();
            assert_eq!(rep_esc.removed_dirs, 0);
            assert!(outside.join("victim/precious.txt").is_file());
            assert!(outside.join("ephemeral/precious.txt").is_file());

            let _ = fs::remove_dir_all(&home_esc);
            let _ = fs::remove_dir_all(&outside);
        }

        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn rustc_action_cache_issue_461_v2_soundness_regressions() {
        // Verifies all three v2.5+ regressions caught against #461:
        // 1. Custom `option_env!()` / `env!()` via `# env-dep:` (unset vs empty vs value)
        // 2. Same-size in-place edit with restored old mtime (Case 5)
        // 3. Rustup-like proxy binary (sibling `rustup` present) is probed live on cwd/env change
        if std::process::Command::new("rustc").arg("-vV").output().is_err() {
            return;
        }
        let home = tmp_dir("rustc-461-soundness");
        let work = tmp_dir("rustc-461-work");
        let repo = Repo::init(&home, "r461").unwrap();

        let src_dir = work.join("src");
        let out_dir = work.join("out");
        fs::create_dir_all(&src_dir).unwrap();
        fs::create_dir_all(&out_dir).unwrap();

        let lib_rs = src_dir.join("lib.rs");
        let nested_rs = src_dir.join("nested.rs");
        fs::write(
            &lib_rs,
            "mod nested;\npub fn val() -> (&'static str, Option<&'static str>) { (nested::VAL, option_env!(\"LAYR_TEST_CUSTOM_ENV\")) }\n",
        )
        .unwrap();
        fs::write(&nested_rs, "pub const VAL: &str = \"11\";\n").unwrap();

        // Age source files well past the 1s racy window so the stat cache engages on trusted FS.
        let past = std::time::SystemTime::now() - Duration::from_secs(60);
        fs::OpenOptions::new().write(true).open(&lib_rs).unwrap().set_modified(past).unwrap();
        fs::OpenOptions::new().write(true).open(&nested_rs).unwrap().set_modified(past).unwrap();

        let args = vec![
            "rustc".to_string(),
            "--crate-name".to_string(),
            "r461sample".to_string(),
            "--crate-type".to_string(),
            "rlib".to_string(),
            "--emit=dep-info,link".to_string(),
            "--out-dir".to_string(),
            out_dir.to_string_lossy().to_string(),
            lib_rs.to_string_lossy().to_string(),
        ];

        // (A) First compile with LAYR_TEST_CUSTOM_ENV unset -> Miss, then repeat -> Hit
        let mut ctx_unset = RustcExecCtx::from_current_process();
        ctx_unset.cwd = work.clone();
        ctx_unset.env.remove("LAYR_TEST_CUSTOM_ENV");

        let miss1 = match RustcActionCache::lookup_in_ctx(&repo.pool, &repo.db, &args, &ctx_unset, None).unwrap() {
            RustcLookupOutcome::Miss(p) => p,
            other => panic!("expected Miss for first compile, got {other:?}"),
        };
        let status = std::process::Command::new("rustc")
            .args(&args[1..])
            .current_dir(&work)
            .env_remove("LAYR_TEST_CUSTOM_ENV")
            .status()
            .unwrap();
        assert!(status.success());
        assert!(RustcActionCache::store_prepared(&repo.pool, &repo.db, &miss1).unwrap().is_some());

        // Repeat with identical env -> Hit
        assert!(matches!(
            RustcActionCache::lookup_in_ctx(&repo.pool, &repo.db, &args, &ctx_unset, None).unwrap(),
            RustcLookupOutcome::Hit { .. }
        ));

        // (B) Change custom env var to empty "" -> MUST Miss (unset != empty!)
        let mut ctx_empty = ctx_unset.clone();
        ctx_empty.env.insert("LAYR_TEST_CUSTOM_ENV".to_string(), String::new());
        let miss_empty = match RustcActionCache::lookup_in_ctx(&repo.pool, &repo.db, &args, &ctx_empty, None).unwrap() {
            RustcLookupOutcome::Miss(p) => p,
            other => panic!("expected Miss when custom env-dep changes unset->empty, got {other:?}"),
        };
        assert!(std::process::Command::new("rustc")
            .args(&args[1..])
            .current_dir(&work)
            .env("LAYR_TEST_CUSTOM_ENV", "")
            .status()
            .unwrap()
            .success());
        assert!(RustcActionCache::store_prepared(&repo.pool, &repo.db, &miss_empty).unwrap().is_some());

        // (C) Change custom env var to "alpha" -> MUST Miss (empty != "alpha")
        let mut ctx_alpha = ctx_unset.clone();
        ctx_alpha.env.insert("LAYR_TEST_CUSTOM_ENV".to_string(), "alpha".to_string());
        assert!(matches!(
            RustcActionCache::lookup_in_ctx(&repo.pool, &repo.db, &args, &ctx_alpha, None).unwrap(),
            RustcLookupOutcome::Miss(_)
        ));

        // (D) Case 5: Same-size in-place edit of nested.rs with restored old mtime -> MUST Miss!
        fs::write(&nested_rs, "pub const VAL: &str = \"22\";\n").unwrap();
        fs::OpenOptions::new().write(true).open(&nested_rs).unwrap().set_modified(past).unwrap();
        assert!(
            matches!(
                RustcActionCache::lookup_in_ctx(&repo.pool, &repo.db, &args, &ctx_unset, None).unwrap(),
                RustcLookupOutcome::Miss(_)
            ),
            "same-size edit with restored mtime must invalidate rustc cache (#461 Case 5)"
        );

        // (E) Leading `+toolchain` selector must pass through cleanly
        let plus_args = vec![
            "rustc".to_string(),
            "+stable".to_string(),
            "--crate-name".to_string(),
            "r461sample".to_string(),
            "--crate-type".to_string(),
            "rlib".to_string(),
            "--emit=dep-info,link".to_string(),
            "--out-dir".to_string(),
            out_dir.to_string_lossy().to_string(),
            lib_rs.to_string_lossy().to_string(),
        ];
        assert!(matches!(
            RustcActionCache::lookup_in_ctx(&repo.pool, &repo.db, &plus_args, &ctx_unset, None).unwrap(),
            RustcLookupOutcome::Passthrough
        ));

        let _ = fs::remove_dir_all(&home);
        let _ = fs::remove_dir_all(&work);
    }

    #[cfg(unix)]
    #[test]
    fn fork_isolates_nested_managed_links_and_preserves_ordinary_links() {
        use std::os::unix::fs::symlink;
        let base = tmp_dir("fork-links");
        let home = base.join("alias");
        symlink(&base, &home).unwrap();
        let repo = Repo::init(&home, "app").unwrap();
        let parent = PathBuf::from(repo.line_new("parent", None, None).unwrap().path);
        let caches = repo.project_dir.join("caches");
        let deps = caches.join("parent/node_modules");
        let build = caches.join("other/build");
        write_file_all(&parent.join("packages/pkg/code"), b"work");
        write_file_all(&deps.join("lib/code"), b"dep");
        write_file_all(&build.join("object"), b"build");
        symlink(&deps, parent.join("node_modules")).unwrap();
        symlink(&build, deps.join("cross")).unwrap();
        symlink(&deps, build.join("cycle")).unwrap();
        symlink("../packages/pkg", deps.join("pkg")).unwrap();
        symlink(parent.join("packages/pkg"), deps.join("abs")).unwrap();
        symlink(parent.canonicalize().unwrap().join("packages/pkg"), deps.join("physical")).unwrap();
        symlink(deps.join("lib"), deps.join("self")).unwrap();
        symlink("../../caches/other/build", parent.join("target")).unwrap();
        symlink("target", parent.join("alias")).unwrap();
        symlink(&home, parent.join("external")).unwrap();
        symlink(caches.join("gone/out"), parent.join("gone")).unwrap();

        let a = PathBuf::from(repo.line_fork("parent", "a").unwrap().path);
        let b = PathBuf::from(repo.line_fork("parent", "b").unwrap().path);
        assert!(a.join("gone").symlink_metadata().unwrap().is_dir());
        assert_eq!(fs::read_link(a.join("alias")).unwrap(), Path::new("target"));
        assert_eq!(fs::read_link(a.join("external")).unwrap(), home);
        for (rel, original) in [("alias/object", "build"), ("node_modules/abs/code", "work"),
            ("node_modules/self/code", "dep"), ("node_modules/cross/cycle/lib/code", "dep")]
        {
            assert_eq!(fs::read_to_string(b.join(rel)).unwrap(), original);
            fs::write(a.join(rel), "child").unwrap();
            assert_eq!(fs::read_to_string(b.join(rel)).unwrap(), original);
        }
        assert_eq!(fs::read_to_string(a.join("node_modules/pkg/code")).unwrap(), "child");
        assert_eq!(fs::read_to_string(a.join("node_modules/physical/code")).unwrap(), "child");
        assert_eq!(fs::read_to_string(parent.join("packages/pkg/code")).unwrap(), "work");
        assert_eq!(fs::read_to_string(deps.join("lib/code")).unwrap(), "dep");
        repo.line_delete("parent", true).unwrap();
        assert_eq!(fs::read_to_string(b.join("node_modules/lib/code")).unwrap(), "dep");
        fs::remove_dir_all(base).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn fork_rejects_cache_escapes_without_leaving_a_partial_line() {
        use std::os::unix::fs::symlink;
        let home = tmp_dir("fork-escape");
        let repo = Repo::init(&home, "app").unwrap();
        let src = PathBuf::from(repo.line_new("src", None, None).unwrap().path);
        let caches = repo.project_dir.join("caches");
        fs::create_dir_all(caches.join("src")).unwrap();
        symlink(&home, caches.join("src/escape")).unwrap();
        for path in ["src/escape", "src/escape/missing", "_unpacked", ""] {
            symlink(caches.join(path), src.join("out")).unwrap();
            assert!(repo.line_fork("src", "bad").is_err());
            assert!(!repo.project_dir.join("lines/bad").exists());
            fs::remove_file(src.join("out")).unwrap();
        }
        fs::remove_dir_all(home).unwrap();
    }

    fn decl(path: &str, adapter: &str) -> CacheDecl {
        CacheDecl { path: path.to_string(), adapter: adapter.to_string(), history: None, limit_gb: None }
    }

    fn no_tmp_leftovers(dir: &Path) -> bool {
        fs::read_dir(dir).unwrap().flatten().all(|e| !e.file_name().to_string_lossy().starts_with(".tmp-"))
    }

    #[cfg(unix)]
    #[test]
    fn restore_miss_keeps_isolated_builds_and_replaces_shared_symlink() {
        let home = tmp_dir("restore-miss");
        let repo = Repo::init(&home, "app").unwrap();
        let main_dir = PathBuf::from(repo.get_line("main").unwrap().unwrap().path);
        write_file_all(&main_dir.join("src/lib.rs"), b"pub fn f() {}\n");
        let c1 = repo.commit("main", CommitOptions { message: "c1".into(), ..Default::default() }).unwrap()[0]
            .oid
            .clone();
        let d = decl("target", "cargo");

        // A physical build dir copied into a line survives a miss untouched.
        let phys = PathBuf::from(repo.line_new("phys", Some(&c1), None).unwrap().path);
        write_file_all(&phys.join("target/debug/app"), b"BIN");
        let rep = CacheManager::materialize_into_line(&repo, "phys", &d, &c1).unwrap();
        assert!(!rep.warm_hit && !rep.cold_fallback && rep.preserved);
        assert!(!fs::symlink_metadata(phys.join("target")).unwrap().file_type().is_symlink());
        assert_eq!(fs::read(phys.join("target/debug/app")).unwrap(), b"BIN");

        // A symlink shared with another line's cache is replaced by this line's own directory.
        let shared = home.join("shared-target");
        write_file_all(&shared.join("marker"), b"PARENT");
        let child = PathBuf::from(repo.line_new("child", Some(&c1), None).unwrap().path);
        std::os::unix::fs::symlink(&shared, child.join("target")).unwrap();
        let rep = CacheManager::materialize_into_line(&repo, "child", &d, &c1).unwrap();
        assert!(!rep.preserved);
        assert_eq!(fs::read_link(child.join("target")).unwrap(), rep.native_dir);
        assert_ne!(rep.native_dir, shared);
        assert_eq!(fs::read(shared.join("marker")).unwrap(), b"PARENT");

        // The line's own non-empty cache is kept on a later miss.
        write_file_all(&rep.native_dir.join("debug/own"), b"OWN");
        let rep = CacheManager::materialize_into_line(&repo, "child", &d, &c1).unwrap();
        assert!(rep.preserved);
        assert_eq!(fs::read(rep.native_dir.join("debug/own")).unwrap(), b"OWN");

        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn restore_failure_keeps_existing_cache_and_cleans_staging() {
        let home = tmp_dir("restore-fail");
        let repo = Repo::init(&home, "app").unwrap();
        let main_dir = PathBuf::from(repo.get_line("main").unwrap().unwrap().path);
        write_file_all(&main_dir.join("src/lib.rs"), b"pub fn f() {}\n");
        let c1 = repo.commit("main", CommitOptions { message: "c1".into(), ..Default::default() }).unwrap()[0]
            .oid
            .clone();
        let d = decl("target", "cargo");
        repo.line_new("agent", Some(&c1), None).unwrap();
        let first = CacheManager::materialize_into_line(&repo, "agent", &d, &c1).unwrap();
        write_file_all(&first.native_dir.join("debug/own"), b"OWN");

        let corrupt = home.join("corrupt");
        write_file_all(&corrupt.join("debug/.fingerprint/app-deadbeefdeadbeef/lib-app.json"), b"{ NOT JSON");
        CacheManager::save_cache(&repo, &c1, "target", &corrupt, "cargo", &PlatformKey::for_adapter("cargo"))
            .unwrap();
        let rep = CacheManager::materialize_into_line(&repo, "agent", &d, &c1).unwrap();
        assert!(!rep.warm_hit && rep.cold_fallback && rep.preserved);
        assert!(rep.diagnostic.as_deref().unwrap().contains("degraded cleanly"));
        assert_eq!(fs::read(rep.native_dir.join("debug/own")).unwrap(), b"OWN");
        assert!(no_tmp_leftovers(rep.native_dir.parent().unwrap()));

        let _ = fs::remove_dir_all(&home);
    }

    #[cfg(unix)]
    #[test]
    fn pnpm_relative_workspace_link_points_at_destination_package() {
        let home = tmp_dir("pnpm-link");
        let repo = Repo::init(&home, "web").unwrap();
        let main_dir = PathBuf::from(repo.get_line("main").unwrap().unwrap().path);
        write_file_all(&main_dir.join("pnpm-lock.yaml"), b"lockfileVersion: '9.0'\n");
        write_file_all(&main_dir.join("packages/demo/index.js"), b"module.exports = 1;\n");
        let c1 = repo.commit("main", CommitOptions { message: "c1".into(), ..Default::default() }).unwrap()[0]
            .oid
            .clone();
        let nm = main_dir.join("node_modules");
        write_file_all(&nm.join(".pnpm/lodash@4/node_modules/lodash/index.js"), b"x");
        std::os::unix::fs::symlink("../packages/demo", nm.join("demo")).unwrap();
        std::os::unix::fs::symlink(".pnpm/lodash@4/node_modules/lodash", nm.join("lodash")).unwrap();
        CacheManager::save_cache(&repo, &c1, "node_modules", &nm, "pnpm", &PlatformKey::for_adapter("pnpm"))
            .unwrap();

        let d = decl("node_modules", "pnpm");
        let child = PathBuf::from(repo.line_new("child", Some(&c1), None).unwrap().path);
        let rep = CacheManager::materialize_into_line(&repo, "child", &d, &c1).unwrap();
        if crate::adapters::registry::check_runtime_gate("pnpm", "relocate", &child).is_ok() {
            assert!(rep.warm_hit, "{:?}", rep.diagnostic);
            assert_eq!(fs::read_link(rep.native_dir.join("demo")).unwrap(), child.join("packages/demo"));
            assert_eq!(
                fs::read_link(rep.native_dir.join("lodash")).unwrap(),
                PathBuf::from(".pnpm/lodash@4/node_modules/lodash")
            );
            assert_eq!(
                fs::canonicalize(child.join("node_modules/demo")).unwrap(),
                fs::canonicalize(child.join("packages/demo")).unwrap()
            );

            // Without the package in the destination, the miss is explicit and nothing is linked.
            let bare = PathBuf::from(repo.line_new("bare", Some(&c1), None).unwrap().path);
            fs::remove_dir_all(bare.join("packages")).unwrap();
            let rep = CacheManager::materialize_into_line(&repo, "bare", &d, &c1).unwrap();
            assert!(!rep.warm_hit && rep.cold_fallback);
            assert!(rep.diagnostic.as_deref().unwrap().contains("broken relative link"));
        } else {
            // Host lacks pnpm >= floor (e.g. regular CI) or node itself: store must stay
            // cold (`unsupported_version` when node is present, `toolchain_unavailable` when
            // node is absent), while NodeAdapter::relocate itself still relocates symlinks.
            let diag = rep.diagnostic.as_deref().unwrap_or("");
            if PlatformKey::for_adapter("pnpm").known() {
                assert!(
                    !rep.warm_hit && rep.cold_fallback && diag.contains("unsupported_version"),
                    "expected unsupported_version cold fallback without pnpm, got: {rep:?}"
                );
            } else {
                assert!(
                    !rep.warm_hit && !rep.cold_fallback && diag.contains("toolchain_unavailable"),
                    "expected toolchain_unavailable without node, got: {rep:?}"
                );
            }
            let direct = home.join("direct-nm");
            layr_objects::reflink_dir_no_replace(&nm, &direct).unwrap();
            let ctx = RelocateContext {
                old_root: Some(main_dir.clone()),
                new_root: child.clone(),
                cache_dir: direct.clone(),
                cache_rel_path: "node_modules".into(),
                baseline_mtime: 1_700_000_000,
            };
            NodeAdapter.relocate(&ctx).unwrap();
            assert_eq!(fs::read_link(direct.join("demo")).unwrap(), child.join("packages/demo"));
            assert_eq!(
                fs::read_link(direct.join("lodash")).unwrap(),
                PathBuf::from(".pnpm/lodash@4/node_modules/lodash")
            );
            let bare = PathBuf::from(repo.line_new("bare", Some(&c1), None).unwrap().path);
            fs::remove_dir_all(bare.join("packages")).unwrap();
            let direct_bare = home.join("direct-nm-bare");
            layr_objects::reflink_dir_no_replace(&nm, &direct_bare).unwrap();
            let err = NodeAdapter
                .relocate(&RelocateContext {
                    old_root: Some(main_dir.clone()),
                    new_root: bare,
                    cache_dir: direct_bare,
                    cache_rel_path: "node_modules".into(),
                    baseline_mtime: 1_700_000_000,
                })
                .unwrap_err();
            assert!(err.to_string().contains("broken relative link"), "{err:#}");
        }

        let _ = fs::remove_dir_all(&home);
    }

    #[cfg(unix)]
    #[test]
    fn fork_checks_live_ninja_copies_against_the_source_root() {
        let home = tmp_dir("fork-ninja");
        let repo = Repo::init(&home, "app").unwrap();
        let main_dir = PathBuf::from(repo.get_line("main").unwrap().unwrap().path);
        write_file_all(&main_dir.join("layr.toml"), b"[caches.out]\npath = \"out\"\nadapter = \"ninja\"\n");
        let c1 = repo.commit("main", CommitOptions { message: "c1".into(), ..Default::default() }).unwrap()[0]
            .oid
            .clone();
        let src = repo.line_new("parent", Some(&c1), None).unwrap();
        let parent = PathBuf::from(&src.path);
        let native = cache_native_dir(&repo.project_dir, "parent", "out", "out");
        std::os::unix::fs::symlink(&native, parent.join("out")).unwrap();
        let none = None::<fn(&mut store::RestoreBatch) -> anyhow::Result<MaterializeReport>>;
        for (i, target) in [format!("{}/out/stamp", parent.display()), "stamp".to_string()].iter().enumerate() {
            let graph = format!("rule w\n  command = echo CHILD > $out\nbuild {target}: w\n");
            write_file_all(&native.join("build.ninja"), graph.as_bytes());
            let child = PathBuf::from(repo.line_fork("parent", &format!("child{i}")).unwrap().path);
            let rep = CacheManager::adopt_or_restore(&repo, &format!("child{i}"), "out", &decl("out", "ninja"),
                Some((&child.join("out"), &parent)), &child, &mut store::RestoreBatch::default(), none).unwrap().unwrap();
            let mount = home.join(format!("mnt{i}"));
            let mut warm = store::prepare_fuse_caches(&repo, &format!("fuse{i}"), &mount,
                Some(&c1), 0, &[], Some(&src)).unwrap();
            assert!(!warm.managed_links.contains_key("out"));
            warm.finish_mount(&repo, &format!("fuse{i}"), &mount, Some(&c1)).unwrap();
            let ninja_admitted =
                crate::adapters::registry::check_runtime_gate("ninja", "relocate", &child).is_ok();
            for rep in [&rep, &warm.reports[0]] {
                if ninja_admitted {
                    assert_eq!(rep.preserved, i == 1, "{:?}", rep.diagnostic);
                    assert_eq!(fs::read_to_string(rep.symlink_path.join("build.ninja")).is_ok_and(|g| g == graph), i == 1);
                    let expected = if i == 0 { "foreign absolute path" } else { "unverified_toolchain" };
                    assert!(rep.diagnostic.as_deref().is_some_and(|d| d.contains(expected)), "{rep:?}");
                } else {
                    assert!(!rep.preserved, "{rep:?}");
                    assert!(
                        rep.diagnostic.as_deref().is_some_and(|d| d.contains("unsupported_version")),
                        "{rep:?}"
                    );
                }
            }
            if !ninja_admitted {
                let check_dir = home.join(format!("direct-ninja-{i}"));
                layr_objects::reflink_dir_no_replace(&native, &check_dir).unwrap();
                let res = NinjaAdapter.relocate(&RelocateContext {
                    old_root: Some(parent.clone()),
                    new_root: child.clone(),
                    cache_dir: check_dir,
                    cache_rel_path: "out".into(),
                    baseline_mtime: 1_700_000_000,
                });
                if i == 0 {
                    assert!(res.unwrap_err().to_string().contains("foreign absolute path"));
                } else {
                    res.unwrap();
                }
            }
        }
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn fuse_prepare_uses_shared_restore_engine() {
        let home = tmp_dir("fuse-prepare");
        let repo = Repo::init(&home, "app").unwrap();
        let main_dir = PathBuf::from(repo.get_line("main").unwrap().unwrap().path);
        write_file_all(&main_dir.join("layr.toml"), b"[caches.build]\npath = \"out\"\nadapter = \"none\"\n");
        let c1 = repo.commit("main", CommitOptions { message: "c1".into(), ..Default::default() }).unwrap()[0]
            .oid
            .clone();
        let out = home.join("out-src");
        write_file_all(&out.join("bin/app"), b"APP");
        CacheManager::save_cache(&repo, &c1, "build", &out, "none", &PlatformKey::for_adapter("none")).unwrap();

        let mount = home.join("mnt");
        let warm = prepare_fuse_warm_caches(&repo, "run-1", &mount, Some(&c1), 0).unwrap();
        let rep = &warm.reports[0];
        assert!(rep.warm_hit && rep.exact_hit, "{:?}", rep.diagnostic);
        assert_eq!(warm.managed_links["out"], rep.native_dir.to_string_lossy());
        assert_eq!(fs::read(rep.native_dir.join("bin/app")).unwrap(), b"APP");
        assert!(fs::symlink_metadata(mount.join("out")).is_err(), "FUSE prepare must not link into the mount");

        let _ = fs::remove_dir_all(&home);
    }
}
