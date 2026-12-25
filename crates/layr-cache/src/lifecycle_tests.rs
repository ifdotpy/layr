use super::*;
use crate::store::{ensure_unpacked_tree, RestoreBatch};
use layr_core::{CacheDecl, CommitOptions, Repo};
use rusqlite::params;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

struct TempDir(PathBuf);
impl std::ops::Deref for TempDir {
    type Target = Path;
    fn deref(&self) -> &Self::Target { &self.0 }
}
impl AsRef<Path> for TempDir {
    fn as_ref(&self) -> &Path { &self.0 }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            let mut stack = vec![self.0.clone()];
            while let Some(d) = stack.pop() {
                if let Ok(m) = fs::symlink_metadata(&d) && !m.file_type().is_symlink() && m.is_dir() {
                    let _ = fs::set_permissions(&d, fs::Permissions::from_mode(m.permissions().mode() | 0o700));
                    if let Ok(rd) = fs::read_dir(&d) { stack.extend(rd.flatten().map(|e| e.path())); }
                }
            }
        }
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn tmp_dir(name: &str) -> TempDir {
    let p = std::env::temp_dir().join(format!(
        "layr2-lifecycle-{name}-{}-{}",
        std::process::id(),
        rand::random::<u32>()
    ));
    let _ = fs::remove_dir_all(&p);
    fs::create_dir_all(&p).unwrap();
    TempDir(p)
}

fn write_all(path: &Path, data: &[u8]) {
    if let Some(p) = path.parent() { fs::create_dir_all(p).unwrap(); }
    fs::write(path, data).unwrap();
}

#[cfg(unix)]
#[test]
fn noop_adapter_donor_adoption_preserves_readonly_mtimes_and_isolates() {
    let home = tmp_dir("noop-donor");
    let repo = Repo::init(&home, "demo").unwrap();
    let main_line = repo.get_line("main").unwrap().unwrap();
    let main_dir = PathBuf::from(&main_line.path);
    write_all(&main_dir.join("layr.toml"), b"[caches.sdk]\npath = \".sdk\"\nadapter = \"none\"\n");
    write_all(&main_dir.join("src/a.txt"), b"v1\n");
    repo.commit("main", CommitOptions { message: "init".into(), ..Default::default() }).unwrap();

    // Populate an SDK-like tree with nested subdirs, read-only files, and a read-only subdir.
    let sdk = main_dir.join(".sdk");
    write_all(&sdk.join("include/api.h"), b"int sdk_v1(void);\n");
    write_all(&sdk.join("ro_dir/lib.a"), b"ARCHIVE-V1");
    write_all(&sdk.join("manifest.json"), b"{\"v\":1}\n");
    let fixed_t = UNIX_EPOCH + Duration::from_secs(1_700_000_123);
    fs::File::open(sdk.join("include/api.h")).unwrap().set_modified(fixed_t).unwrap();
    fs::File::open(sdk.join("ro_dir/lib.a")).unwrap().set_modified(fixed_t).unwrap();
    fs::set_permissions(sdk.join("include/api.h"), fs::Permissions::from_mode(0o444)).unwrap();
    fs::set_permissions(sdk.join("ro_dir/lib.a"), fs::Permissions::from_mode(0o444)).unwrap();
    fs::set_permissions(sdk.join("ro_dir"), fs::Permissions::from_mode(0o555)).unwrap();

    let decl = CacheDecl { path: ".sdk".into(), adapter: "none".into(), history: None, limit_gb: None };
    let child = repo.line_new_with_options("child", Some("main"), None, true).unwrap();
    let child_dir = PathBuf::from(&child.path);
    let mut batch = RestoreBatch::for_snapshot(&child);
    let rep = CacheManager::adopt_from_donor_lines(&repo, &child, Some("main"), "sdk", &decl, false, false, &mut batch)
        .unwrap()
        .expect("should adopt live sdk cache from main without any central store");
    assert!(rep.warm_hit && rep.exact_hit);
    assert!(child_dir.join(".sdk").is_symlink(), "non-in-workspace cache should install managed symlink");
    assert_eq!(fs::read(child_dir.join(".sdk/include/api.h")).unwrap(), b"int sdk_v1(void);\n");
    assert_eq!(fs::read(child_dir.join(".sdk/ro_dir/lib.a")).unwrap(), b"ARCHIVE-V1");
    assert_eq!(fs::metadata(child_dir.join(".sdk/include/api.h")).unwrap().permissions().mode() & 0o777, 0o444);
    assert_eq!(fs::metadata(child_dir.join(".sdk/ro_dir")).unwrap().permissions().mode() & 0o777, 0o555);
    assert_eq!(fs::metadata(child_dir.join(".sdk/include/api.h")).unwrap().modified().unwrap(), fixed_t);

    // Zero central store entries or _unpacked dirs were created.
    assert_eq!(CacheManager::stats(&repo).unwrap().cache_entry_count, 0);
    assert!(!repo.project_dir.join("caches/_unpacked").exists());

    // Mutating and deleting inside child does not touch main.
    fs::write(child_dir.join(".sdk/manifest.json"), b"{\"v\":999}\n").unwrap();
    fs::remove_file(child_dir.join(".sdk/include/api.h")).unwrap();
    assert_eq!(fs::read(main_dir.join(".sdk/manifest.json")).unwrap(), b"{\"v\":1}\n");
    assert_eq!(fs::read(main_dir.join(".sdk/include/api.h")).unwrap(), b"int sdk_v1(void);\n");

    // Closing child retires caches/child immediately and trash sweep handles 0555 subdirs.
    repo.mark_line_cache_owner(&child);
    repo.line_delete("child", true).unwrap();
    assert!(!repo.project_dir.join("caches/child").exists(), "closed line cache dir must be retired");
    assert!(repo.sweep_trash() > 0, "trash sweep must clean 0555 subdirs");
}

#[test]
fn promote_landed_caches_promotes_cleanly_and_fails_closed_on_corrupt_source() {
    let home = tmp_dir("promote-land");
    let repo = Repo::init(&home, "demo").unwrap();
    let main_dir = PathBuf::from(repo.get_line("main").unwrap().unwrap().path);
    write_all(
        &main_dir.join("layr.toml"),
        b"[caches.sdk]\npath = \".sdk\"\nadapter = \"none\"\n[caches.graph]\npath = \"out\"\nadapter = \"gn\"\n",
    );
    write_all(&main_dir.join("src.txt"), b"v1\n");
    repo.commit("main", CommitOptions { message: "c1".into(), ..Default::default() }).unwrap();

    // Seed main's existing caches.
    write_all(&main_dir.join(".sdk/file.txt"), b"sdk-v1");
    write_all(&main_dir.join("out/build.ninja"), b"build x: phony\n");
    write_all(&main_dir.join("out/x"), b"main-good-out");
    let old_t = SystemTime::now() - Duration::from_secs(60);
    fs::File::open(main_dir.join(".sdk/file.txt")).unwrap().set_modified(old_t).unwrap();
    fs::File::open(main_dir.join(".sdk")).unwrap().set_modified(old_t).unwrap();

    // Fork feat, update commit + caches (valid newer sdk, CORRUPT ninja .ninja_deps v99).
    let feat = repo.line_new_with_options("feat", Some("main"), None, true).unwrap();
    let feat_dir = PathBuf::from(&feat.path);
    write_all(&feat_dir.join("src.txt"), b"v2\n");
    let c2 = repo.commit("feat", CommitOptions { message: "c2".into(), ..Default::default() }).unwrap()[0].oid.clone();
    write_all(&feat_dir.join(".sdk/file.txt"), b"sdk-v2");
    write_all(&feat_dir.join("out/build.ninja"), b"build x: phony\n");
    write_all(&feat_dir.join("out/x"), b"corrupt-out");
    let mut bad_deps = b"# ninjadeps\n".to_vec();
    bad_deps.extend(99u32.to_le_bytes());
    write_all(&feat_dir.join("out/.ninja_deps"), &bad_deps);

    // Land feat into main cleanly.
    let res = repo.merge("main", "feat").unwrap();
    assert!(!res.has_conflicts);

    let prom = CacheManager::promote_landed_caches(&repo, "feat", "main", &c2, &res.commit_oid).unwrap();
    assert_eq!(prom.promoted, vec!["sdk".to_string()], "valid sdk must promote: {prom:?}");
    assert!(prom.skipped.contains_key("graph"), "corrupt ninja graph must be skipped: {prom:?}");
    assert_eq!(fs::read(main_dir.join(".sdk/file.txt")).unwrap(), b"sdk-v2");
    assert_eq!(fs::read(main_dir.join("out/x")).unwrap(), b"main-good-out", "existing valid target cache must stay untouched");
}

#[test]
fn gc_unreachable_keeps_open_line_roots_and_sweeps_unreachable_and_orphans() {
    let home = tmp_dir("gc-reach");
    let repo = Repo::init(&home, "demo").unwrap();
    let main_dir = PathBuf::from(repo.get_line("main").unwrap().unwrap().path);
    let plat = PlatformKey::exact("linux", "x86_64", "rustc-test");

    // Build commit chain C0 -> C1 -> C2 -> C3 on main.
    let mut commits = Vec::new();
    for i in 0..4 {
        write_all(&main_dir.join("src/lib.rs"), format!("pub fn v() -> u32 {{ {i} }}\n").as_bytes());
        let oid = repo.commit("main", CommitOptions { message: format!("c{i}"), ..Default::default() }).unwrap()[0].oid.clone();
        commits.push(oid);
    }
    let (c0, c1, c2, c3) = (&commits[0], &commits[1], &commits[2], &commits[3]);

    // Open feature line `feat` based on C1 with its own commit C4 (no cache saved at C4, so nearest warm ancestor is C1).
    let feat = repo.line_new_with_options("feat", Some(c1), None, true).unwrap();
    write_all(&PathBuf::from(&feat.path).join("feat.txt"), b"open\n");
    let _c4 = repo.commit("feat", CommitOptions { message: "c4".into(), ..Default::default() }).unwrap()[0].oid.clone();

    // Closed feature line `old-feat` based on C0 with commit F_old, then close it.
    let old_feat = repo.line_new_with_options("old-feat", Some(c0), None, true).unwrap();
    write_all(&PathBuf::from(&old_feat.path).join("old.txt"), b"closed\n");
    let f_old = repo.commit("old-feat", CommitOptions { message: "f_old".into(), ..Default::default() }).unwrap()[0].oid.clone();
    repo.line_delete("old-feat", true).unwrap();

    // Seed caches at C0, C1, C2, C3, and F_old, plus unpack each tree.
    let mut entries = Vec::new();
    for (tag, oid) in [("c0", c0), ("c1", c1), ("c2", c2), ("c3", c3), ("fold", &f_old)] {
        let dir = home.join(format!("seed-{tag}"));
        write_all(&dir.join("out.bin"), format!("artifact-{tag}").as_bytes());
        let rec = CacheManager::save_seed(&repo, oid, "target", &dir, "none", &plat).unwrap();
        ensure_unpacked_tree(&repo, &rec.tree_id).unwrap();
        entries.push((tag, rec));
    }

    // Backdate timestamps beyond EVICT_PROTECT_RECENT_SECS so reachability (not recent grace) decides.
    let old_ts = layr_core::now_unix() - EVICT_PROTECT_RECENT_SECS - 120;
    repo.db.write(|tx| {
        tx.execute("UPDATE cache_entries SET created_at = ?1, last_used_at = ?1", params![old_ts])?;
        tx.execute(
            "INSERT INTO action_cache (key, object_id, bytes, created_at, last_used_at) VALUES ('cc-key-1', '0000000000000000000000000000000000000000000000000000000000000000', 4096, ?1, ?1)",
            params![old_ts],
        )?;
        Ok(())
    }).unwrap();

    // Create an orphaned closed-line cache dir and an orphaned closed-line work slot, plus a live line cache dir.
    let orphan_line_cache = repo.project_dir.join("caches/ghost-closed");
    let live_line_cache = repo.project_dir.join("caches/feat/sdk");
    let orphan_slot = repo.project_dir.join("caches").join(layr_core::WORK_SLOTS_DIR).join("-deadslot/v3-abc");
    let live_slot = repo.project_dir.join("caches").join(layr_core::WORK_SLOTS_DIR).join(feat.storage_key()).join("v3-live");
    write_all(&orphan_line_cache.join("old.bin"), b"orphan");
    write_all(&live_line_cache.join("keep.bin"), b"live");
    write_all(&orphan_slot.join("slot.bin"), b"dead-slot");
    write_all(&live_slot.join("slot.bin"), b"live-slot");
    let old_sys = SystemTime::now() - Duration::from_secs(EVICT_PROTECT_RECENT_SECS as u64 + 120);
    fs::File::open(&orphan_line_cache).unwrap().set_modified(old_sys).unwrap();

    // Dry-run reports exact eviction plan without deleting anything.
    let dry = CacheManager::gc_unreachable(&repo, true).unwrap();
    assert_eq!(dry.mode, "reachable");
    assert!(dry.dry_run);
    assert_eq!(dry.active_lines, 2); // main + feat
    assert_eq!(dry.kept_cache_entries, 3); // C1 (feat ancestor), C2 (main parent rollback), C3 (main HEAD)
    assert_eq!(dry.evicted_cache_entries, 2); // C0 + F_old
    assert_eq!(dry.cleaned_unpacked_dirs, 2);
    assert_eq!(dry.removed_orphan_line_dirs, 1);
    assert_eq!(dry.removed_orphan_work_slots, 1);
    assert_eq!(dry.action_cache_entries, 1);
    assert_eq!(dry.action_cache_bytes, 4096);
    assert_eq!(CacheManager::stats(&repo).unwrap().cache_entry_count, 5, "dry-run must delete nothing");
    assert!(orphan_line_cache.exists());

    // Live run sweeps ONLY unreachable items and preserves all reachable items + action_cache.
    let live = CacheManager::gc_unreachable(&repo, false).unwrap();
    assert!(!live.dry_run);
    assert_eq!(live.kept_cache_entries, 3);
    assert_eq!(live.evicted_cache_entries, 2);
    assert_eq!(live.cleaned_unpacked_dirs, 2);
    assert_eq!(live.removed_orphan_line_dirs, 1);
    assert_eq!(live.removed_orphan_work_slots, 1);
    assert_eq!(live.action_cache_entries, 1);

    let remaining_commits: std::collections::BTreeSet<String> = CacheManager::stats(&repo)
        .unwrap()
        .entries
        .into_iter()
        .map(|e| e.commit_oid)
        .collect();
    assert!(remaining_commits.contains(c1), "feat ancestor C1 must be kept");
    assert!(remaining_commits.contains(c2), "main immediate parent C2 must be kept");
    assert!(remaining_commits.contains(c3), "main HEAD C3 must be kept");
    assert!(!remaining_commits.contains(c0), "superseded C0 must be evicted");
    assert!(!remaining_commits.contains(&f_old), "closed line F_old must be evicted");

    assert!(!orphan_line_cache.exists(), "orphaned line cache dir must be swept");
    assert!(live_line_cache.exists(), "open line cache dir must be kept");
    assert!(!orphan_slot.exists(), "orphaned work slot must be swept");
    assert!(live_slot.exists(), "open line work slot must be kept");
    assert_eq!(CacheManager::stats(&repo).unwrap().action_cache_count, 1, "action_cache must not be deleted");
}

#[test]
fn gc_unreachable_protects_active_leases_and_recent_entries() {
    let home = tmp_dir("gc-leases");
    let repo = Repo::init(&home, "demo").unwrap();
    let main_dir = PathBuf::from(repo.get_line("main").unwrap().unwrap().path);
    let plat = PlatformKey::exact("linux", "x86_64", "rustc-test");

    write_all(&main_dir.join("a.txt"), b"1");
    let c0 = repo.commit("main", CommitOptions { message: "c0".into(), ..Default::default() }).unwrap()[0].oid.clone();
    write_all(&main_dir.join("a.txt"), b"2");
    let c1 = repo.commit("main", CommitOptions { message: "c1".into(), ..Default::default() }).unwrap()[0].oid.clone();
    write_all(&main_dir.join("a.txt"), b"3");
    let c2 = repo.commit("main", CommitOptions { message: "c2".into(), ..Default::default() }).unwrap()[0].oid.clone();
    write_all(&main_dir.join("a.txt"), b"4");
    let _c3 = repo.commit("main", CommitOptions { message: "c3".into(), ..Default::default() }).unwrap()[0].oid.clone();

    // C0 is unreachable (main is at C3, parent C2, C1 is also unreachable).
    // Give C0 an active `_unpacked` shared lock and C1 a recent timestamp.
    let d0 = home.join("d0");
    write_all(&d0.join("x"), b"leased");
    let r0 = CacheManager::save_seed(&repo, &c0, "target", &d0, "none", &plat).unwrap();
    let u0 = ensure_unpacked_tree(&repo, &r0.tree_id).unwrap();

    let d1 = home.join("d1");
    write_all(&d1.join("x"), b"recent");
    let r1 = CacheManager::save_seed(&repo, &c1, "target", &d1, "none", &plat).unwrap();

    let d2 = home.join("d2");
    write_all(&d2.join("x"), b"main-parent");
    let _r2 = CacheManager::save_seed(&repo, &c2, "target", &d2, "none", &plat).unwrap();

    let old_ts = layr_core::now_unix() - EVICT_PROTECT_RECENT_SECS - 120;
    repo.db.write(|tx| {
        tx.execute("UPDATE cache_entries SET created_at = ?1, last_used_at = ?1 WHERE commit_oid = ?2", params![old_ts, c0])?;
        Ok(())
    }).unwrap();

    // Hold shared lease on C0's unpacked tree AND an exclusive lock on a closed work slot.
    let _lease = lock_unpacked_shared(&repo, &r0.tree_id.to_hex()).unwrap();
    let locked_slot_dir = repo.project_dir.join("caches").join(layr_core::WORK_SLOTS_DIR).join("-busy-slot");
    let locked_slot_lock = locked_slot_dir.join("v3-abc.lock");
    write_all(&locked_slot_dir.join("v3-abc/out"), b"busy");
    let lock_f = fs::OpenOptions::new().create(true).truncate(false).read(true).write(true).open(&locked_slot_lock).unwrap();
    lock_f.lock().unwrap();

    let rep = CacheManager::gc_unreachable(&repo, false).unwrap();
    assert_eq!(rep.evicted_cache_entries, 0, "leased C0 and recent C1 must both be protected: {rep:?}");
    assert_eq!(rep.kept_cache_entries, 3);
    assert!(u0.exists(), "leased _unpacked tree must stay");
    assert!(locked_slot_dir.exists(), "locked work slot must stay");
    assert!(rep.in_use_skipped.iter().any(|s| s.contains("-busy-slot")), "{:?}", rep.in_use_skipped);
    assert!(rep.in_use_skipped.iter().any(|s| s.contains(&r0.tree_id.to_hex())), "{:?}", rep.in_use_skipped);

    // Release lease and lock, then verify zero-grace sweep cleans C0, C1, and the unlocked slot.
    // A process spawned concurrently by another test thread may hold a copy of the lock fd until
    // exec, so retry briefly if in_use_skipped is non-empty (same pattern as store eviction tests).
    drop(_lease);
    drop(lock_f);
    let mut evicted_total = 0usize;
    let mut rep2 = CacheManager::gc_unreachable_with_grace(&repo, false, Duration::ZERO).unwrap();
    evicted_total += rep2.evicted_cache_entries;
    for _ in 0..200 {
        if rep2.in_use_skipped.is_empty() && rep2.kept_cache_entries == 1 { break; }
        std::thread::sleep(Duration::from_millis(10));
        rep2 = CacheManager::gc_unreachable_with_grace(&repo, false, Duration::ZERO).unwrap();
        evicted_total += rep2.evicted_cache_entries;
    }
    assert_eq!(evicted_total, 2, "C0 and C1 now unreachable: {rep2:?}");
    assert_eq!(rep2.kept_cache_entries, 1); // C2 (main parent)
    assert!(!u0.exists());
    assert!(!locked_slot_dir.exists());
    let _ = r1;
}
