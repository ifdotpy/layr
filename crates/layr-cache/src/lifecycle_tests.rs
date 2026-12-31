use super::*;
use crate::store::{RestoreBatch, ensure_unpacked_tree};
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
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}
impl AsRef<Path> for TempDir {
    fn as_ref(&self) -> &Path {
        &self.0
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let mut stack = vec![self.0.clone()];
        while let Some(d) = stack.pop() {
            let Ok(m) = fs::symlink_metadata(&d) else { continue };
            if m.file_type().is_symlink() {
                continue;
            }
            #[cfg(unix)]
            if m.is_dir() {
                let _ = fs::set_permissions(&d, fs::Permissions::from_mode(m.permissions().mode() | 0o700));
                if let Ok(rd) = fs::read_dir(&d) {
                    stack.extend(rd.flatten().map(|e| e.path()));
                }
            }
            #[cfg(not(unix))]
            {
                let mut perms = m.permissions();
                if perms.readonly() {
                    perms.set_readonly(false);
                    let _ = fs::set_permissions(&d, perms);
                }
                if m.is_dir()
                    && let Ok(rd) = fs::read_dir(&d)
                {
                    stack.extend(rd.flatten().map(|e| e.path()));
                }
            }
        }
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn tmp_dir(name: &str) -> TempDir {
    let p = std::env::temp_dir().join(format!("layr2-lifecycle-{name}-{}-{}", std::process::id(), rand::random::<u32>()));
    let _ = fs::remove_dir_all(&p);
    fs::create_dir_all(&p).unwrap();
    TempDir(p)
}

fn write_all(path: &Path, data: &[u8]) {
    if let Some(p) = path.parent() {
        fs::create_dir_all(p).unwrap();
    }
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

#[cfg(unix)]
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
    let new_t = SystemTime::now() + Duration::from_secs(60);
    fs::File::open(main_dir.join(".sdk/file.txt")).unwrap().set_modified(old_t).unwrap();
    #[cfg(unix)]
    fs::File::open(main_dir.join(".sdk")).unwrap().set_modified(old_t).unwrap();

    // Fork feat, update commit + caches (valid newer sdk, CORRUPT ninja .ninja_deps v99).
    let feat = repo.line_new_with_options("feat", Some("main"), None, true).unwrap();
    let feat_dir = PathBuf::from(&feat.path);
    write_all(&feat_dir.join("src.txt"), b"v2\n");
    let c2 = repo.commit("feat", CommitOptions { message: "c2".into(), ..Default::default() }).unwrap()[0].oid.clone();
    write_all(&feat_dir.join(".sdk/file.txt"), b"sdk-v2");
    fs::File::open(feat_dir.join(".sdk/file.txt")).unwrap().set_modified(new_t).unwrap();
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
    #[cfg(unix)]
    {
        let old_sys = SystemTime::now() - Duration::from_secs(EVICT_PROTECT_RECENT_SECS as u64 + 120);
        fs::File::open(&orphan_line_cache).unwrap().set_modified(old_sys).unwrap();
    }

    // Dry-run reports exact eviction plan without deleting anything.
    #[cfg(unix)]
    let dry = CacheManager::gc_unreachable(&repo, true).unwrap();
    #[cfg(not(unix))]
    let dry = CacheManager::gc_unreachable_with_grace(&repo, true, Duration::ZERO).unwrap();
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
    assert_eq!(
        dry.freed_bytes,
        dry.cleaned_unpacked_bytes + dry.removed_orphan_line_bytes + dry.removed_orphan_work_slot_bytes,
        "freed_bytes must not double-count evicted_cache_bytes + cleaned_unpacked_bytes"
    );
    assert_eq!(CacheManager::stats(&repo).unwrap().cache_entry_count, 5, "dry-run must delete nothing");
    assert!(orphan_line_cache.exists());

    // Live run sweeps ONLY unreachable items and preserves all reachable items + action_cache.
    #[cfg(unix)]
    let live = CacheManager::gc_unreachable(&repo, false).unwrap();
    #[cfg(not(unix))]
    let live = CacheManager::gc_unreachable_with_grace(&repo, false, Duration::ZERO).unwrap();
    assert!(!live.dry_run);
    assert_eq!(live.kept_cache_entries, 3);
    assert_eq!(live.evicted_cache_entries, 2);
    assert_eq!(live.cleaned_unpacked_dirs, 2);
    assert_eq!(live.removed_orphan_line_dirs, 1);
    assert_eq!(live.removed_orphan_work_slots, 1);
    assert_eq!(live.action_cache_entries, 1);

    let remaining_commits: std::collections::BTreeSet<String> =
        CacheManager::stats(&repo).unwrap().entries.into_iter().map(|e| e.commit_oid).collect();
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
fn gc_unreachable_preserves_external_workspace_entries() {
    let home = tmp_dir("gc-ext-ws");
    let repo = Repo::init(&home, "demo").unwrap();
    let main_dir = PathBuf::from(repo.get_line("main").unwrap().unwrap().path);
    let plat = PlatformKey::exact("linux", "x86_64", "rustc-test");

    write_all(&main_dir.join("a.txt"), b"0");
    let c0 = repo.commit("main", CommitOptions { message: "c0".into(), ..Default::default() }).unwrap()[0].oid.clone();
    write_all(&main_dir.join("a.txt"), b"1");
    let _c1 = repo.commit("main", CommitOptions { message: "c1".into(), ..Default::default() }).unwrap()[0].oid.clone();
    write_all(&main_dir.join("a.txt"), b"2");
    let c2 = repo.commit("main", CommitOptions { message: "c2".into(), ..Default::default() }).unwrap()[0].oid.clone();
    write_all(&main_dir.join("a.txt"), b"3");
    let _c3 = repo.commit("main", CommitOptions { message: "c3".into(), ..Default::default() }).unwrap()[0].oid.clone();

    let d_managed = home.join("d-managed");
    write_all(&d_managed.join("x"), b"managed-old");
    CacheManager::save_seed(&repo, &c0, "target", &d_managed, "none", &plat).unwrap();
    let d_parent = home.join("d-parent");
    write_all(&d_parent.join("x"), b"managed-parent");
    CacheManager::save_seed(&repo, &c2, "target", &d_parent, "none", &plat).unwrap();

    // External `--workspace` commit OID does not live in `commits`.
    let ext_oid = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";
    let d_ext = home.join("d-ext");
    write_all(&d_ext.join("x"), b"external");
    let ext_rec = CacheManager::save_seed(&repo, ext_oid, "target", &d_ext, "none", &plat).unwrap();
    ensure_unpacked_tree(&repo, &ext_rec.tree_id).unwrap();

    let old_ts = layr_core::now_unix() - EVICT_PROTECT_RECENT_SECS - 120;
    repo.db
        .write(|tx| {
            tx.execute("UPDATE cache_entries SET created_at = ?1, last_used_at = ?1", params![old_ts])?;
            Ok(())
        })
        .unwrap();

    let rep = CacheManager::gc_unreachable_with_grace(&repo, false, Duration::ZERO).unwrap();
    assert_eq!(rep.evicted_cache_entries, 1, "only unreachable managed C0 should be evicted: {rep:?}");
    assert_eq!(rep.kept_cache_entries, 2, "main parent C2 and external commit cache must survive: {rep:?}");
    let remaining: std::collections::BTreeSet<String> =
        CacheManager::stats(&repo).unwrap().entries.into_iter().map(|e| e.commit_oid).collect();
    assert!(remaining.contains(ext_oid) && remaining.contains(&c2) && !remaining.contains(&c0), "{remaining:?}");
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
    repo.db
        .write(|tx| {
            tx.execute("UPDATE cache_entries SET created_at = ?1, last_used_at = ?1 WHERE commit_oid = ?2", params![old_ts, c0])?;
            Ok(())
        })
        .unwrap();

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
        if rep2.in_use_skipped.is_empty() && rep2.kept_cache_entries == 1 {
            break;
        }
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

fn snapshot_tree(root: &Path) -> std::collections::BTreeSet<PathBuf> {
    let mut out = std::collections::BTreeSet::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            let p = e.path();
            if let Ok(rel) = p.strip_prefix(root) {
                out.insert(rel.to_path_buf());
            }
            if e.file_type().is_ok_and(|ft| !ft.is_symlink() && ft.is_dir()) {
                stack.push(p);
            }
        }
    }
    out
}

#[cfg(unix)]
#[test]
fn symlink_escape_rejected_and_internal_relative_symlink_allowed() {
    use std::os::unix::fs::symlink;

    let home = tmp_dir("symlink-containment");
    let repo = Repo::init(&home, "demo").unwrap();
    let main_dir = PathBuf::from(repo.get_line("main").unwrap().unwrap().path);
    write_all(&main_dir.join("layr.toml"), b"[caches.sdk]\npath = \".sdk\"\nadapter = \"none\"\n");
    write_all(&main_dir.join("src.txt"), b"v1\n");
    repo.commit("main", CommitOptions { message: "init".into(), ..Default::default() }).unwrap();

    // 1. Valid internal relative symlink inside `.sdk` (e.g. blink/view/icudtl.dat -> ../../electron/d1/view/icudtl.dat).
    let sdk = main_dir.join(".sdk");
    write_all(&sdk.join("electron/d1/view/icudtl.dat"), b"ICU-DATA");
    fs::create_dir_all(sdk.join("blink/view")).unwrap();
    symlink("../../electron/d1/view/icudtl.dat", sdk.join("blink/view/icudtl.dat")).unwrap();

    let decl = CacheDecl { path: ".sdk".into(), adapter: "none".into(), history: None, limit_gb: None };
    let child_ok = repo.line_new_with_options("child-ok", Some("main"), None, true).unwrap();
    let mut batch = RestoreBatch::for_snapshot(&child_ok);
    let rep = CacheManager::adopt_from_donor_lines(&repo, &child_ok, Some("main"), "sdk", &decl, false, false, &mut batch)
        .unwrap()
        .expect("internal relative symlink inside cache root must be allowed");
    assert!(rep.warm_hit);
    assert_eq!(fs::read(Path::new(&child_ok.path).join(".sdk/blink/view/icudtl.dat")).unwrap(), b"ICU-DATA");
    // Close `child-ok` so `main` is the sole donor for the rejection checks below.
    repo.line_delete("child-ok", true).unwrap();

    // 2. Direct escaping relative symlink must be rejected.
    write_all(&home.join("outside.txt"), b"SECRET");
    symlink("../../../outside.txt", sdk.join("escape_rel")).unwrap();
    let child_rel = repo.line_new_with_options("child-rel", Some("main"), None, true).unwrap();
    let mut batch2 = RestoreBatch::for_snapshot(&child_rel);
    assert!(
        CacheManager::adopt_from_donor_lines(&repo, &child_rel, Some("main"), "sdk", &decl, false, false, &mut batch2)
            .unwrap()
            .is_none(),
        "relative symlink escaping cache root must be rejected"
    );
    fs::remove_file(sdk.join("escape_rel")).unwrap();

    // 3. Absolute symlink must be rejected.
    symlink(home.join("outside.txt"), sdk.join("escape_abs")).unwrap();
    let mut batch3 = RestoreBatch::for_snapshot(&child_rel);
    assert!(
        CacheManager::adopt_from_donor_lines(&repo, &child_rel, Some("main"), "sdk", &decl, false, false, &mut batch3)
            .unwrap()
            .is_none(),
        "absolute symlink inside cache must be rejected"
    );
    fs::remove_file(sdk.join("escape_abs")).unwrap();

    // 4. Chained intermediate directory symlink escape (`a -> b`, `b/c -> ../../../outside.txt`) must be rejected.
    fs::create_dir_all(sdk.join("b")).unwrap();
    symlink("b", sdk.join("a")).unwrap();
    symlink("../../../outside.txt", sdk.join("b/c")).unwrap();
    symlink("a/c", sdk.join("indirect")).unwrap();
    let mut batch4 = RestoreBatch::for_snapshot(&child_rel);
    assert!(
        CacheManager::adopt_from_donor_lines(&repo, &child_rel, Some("main"), "sdk", &decl, false, false, &mut batch4)
            .unwrap()
            .is_none(),
        "chained symlink escaping cache root must be rejected"
    );
    fs::remove_file(sdk.join("indirect")).unwrap();
    fs::remove_file(sdk.join("b/c")).unwrap();
    fs::remove_file(sdk.join("a")).unwrap();
    fs::remove_dir(sdk.join("b")).unwrap();

    // 4b. POSIX symlink-then-`..` escape (`a/b/c/up -> ../../..` + `a/b/c/escape -> up/../outside`)
    // must be rejected (must not lexically collapse `up/..` before expanding `up`).
    fs::create_dir_all(sdk.join("a/b/c")).unwrap();
    symlink("../../..", sdk.join("a/b/c/up")).unwrap();
    symlink("up/../outside", sdk.join("a/b/c/escape")).unwrap();
    let mut batch4b = RestoreBatch::for_snapshot(&child_rel);
    assert!(
        CacheManager::adopt_from_donor_lines(&repo, &child_rel, Some("main"), "sdk", &decl, false, false, &mut batch4b)
            .unwrap()
            .is_none(),
        "POSIX symlink-then-parent escape (`up/../outside`) must be rejected"
    );

    // 5. Symlink entry under `caches/_unpacked/` must NEVER be followed or deleted by `gc_unreachable`.
    let outside_dir = home.join("outside-unpacked-target");
    write_all(&outside_dir.join("keep.txt"), b"DO-NOT-DELETE");
    let unpacked = repo.project_dir.join("caches/_unpacked");
    fs::create_dir_all(&unpacked).unwrap();
    symlink(&outside_dir, unpacked.join("deadbeef")).unwrap();
    let gc = CacheManager::gc_unreachable_with_grace(&repo, false, Duration::ZERO).unwrap();
    assert_eq!(gc.cleaned_unpacked_dirs, 0);
    assert_eq!(fs::read(outside_dir.join("keep.txt")).unwrap(), b"DO-NOT-DELETE");
}

#[test]
fn sentinel_only_cargo_target_and_degraded_meta_are_rejected() {
    let home = tmp_dir("sentinel-only");
    let repo = Repo::init(&home, "demo").unwrap();
    let main_dir = PathBuf::from(repo.get_line("main").unwrap().unwrap().path);
    write_all(&main_dir.join("layr.toml"), b"[caches.cargo]\npath = \"target\"\nadapter = \"cargo\"\n");
    write_all(&main_dir.join("Cargo.toml"), b"[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n");
    write_all(&main_dir.join("src/lib.rs"), b"pub fn x() -> i32 { 1 }\n");
    let c1 = repo.commit("main", CommitOptions { message: "init".into(), ..Default::default() }).unwrap()[0].oid.clone();

    // Populate ONLY Cargo sentinel files (no real build outputs -> input_floor == Ok(None)).
    let target = main_dir.join("target");
    write_all(&target.join("CACHEDIR.TAG"), b"Signature: 8a477f597d28d172789f06886806bc55\n");
    write_all(&target.join(".rustc_info.json"), b"{}");
    write_all(&target.join(".cargo-lock"), b"");

    let decl = CacheDecl { path: "target".into(), adapter: "cargo".into(), history: None, limit_gb: None };
    let child = repo.line_new_with_options("child", Some("main"), None, true).unwrap();
    let mut batch = RestoreBatch::for_snapshot(&child);
    assert!(
        CacheManager::adopt_from_donor_lines(&repo, &child, Some("main"), "cargo", &decl, false, false, &mut batch)
            .unwrap()
            .is_none(),
        "sentinel-only Cargo target/ must be rejected instead of fabricating clean v3 evidence"
    );

    // Also add a dummy output with degraded metadata (`version = 3`, `source_commit = Some(c1)`, `obligations = None`).
    write_all(&target.join("debug/deps/libdemo.rlib"), b"rlib");
    let degraded = crate::adapters::CacheOriginMeta {
        origin_root: Some(main_dir.to_string_lossy().into_owned()),
        adapter: "cargo".into(),
        baseline_mtime: 1,
        version: crate::adapters::ORIGIN_VERSION,
        source_commit: Some(c1),
        obligations: None,
        ..Default::default()
    };
    degraded.save(&target).unwrap();
    let mut batch2 = RestoreBatch::for_snapshot(&child);
    assert!(
        CacheManager::adopt_from_donor_lines(&repo, &child, Some("main"), "cargo", &decl, false, false, &mut batch2)
            .unwrap()
            .is_none(),
        "degraded v3 metadata with obligations = None must be rejected"
    );
}

#[test]
fn private_layer_mismatch_rejects_donor_and_promotion() {
    let home = tmp_dir("layer-mismatch");
    let repo = Repo::init(&home, "demo").unwrap();
    let main_dir = PathBuf::from(repo.get_line("main").unwrap().unwrap().path);
    write_all(&main_dir.join("layr.toml"), b"[caches.sdk]\npath = \".sdk\"\nadapter = \"none\"\n");
    write_all(&main_dir.join("src.txt"), b"v1\n");
    let c1 = repo.commit("main", CommitOptions { message: "init".into(), ..Default::default() }).unwrap()[0].oid.clone();
    write_all(&main_dir.join(".sdk/ver.txt"), b"sdk-v1");

    let child = repo.line_new_with_options("child", Some("main"), None, true).unwrap();
    // Attach a stacked private layer on `main` only so donor and child layer stacks diverge.
    let heads_with_private = format!(r#"{{"main":"{c1}","private":"{c1}"}}"#);
    repo.db
        .write(|tx| {
            tx.execute("UPDATE lines SET layer_heads_json = ?1 WHERE name = 'main'", params![heads_with_private])?;
            Ok(())
        })
        .unwrap();

    let decl = CacheDecl { path: ".sdk".into(), adapter: "none".into(), history: None, limit_gb: None };
    let mut batch = RestoreBatch::for_snapshot(&child);
    assert!(
        CacheManager::adopt_from_donor_lines(&repo, &child, Some("main"), "sdk", &decl, false, false, &mut batch)
            .unwrap()
            .is_none(),
        "donor with mismatched stacked private layer must be rejected"
    );

    // Promote must also skip when non-main layers differ.
    let prom = CacheManager::promote_landed_caches(&repo, "main", "child", &c1, &c1).unwrap();
    assert!(prom.promoted.is_empty());
}

#[cfg(unix)]
#[test]
fn transfer_rollback_restores_dst_native_on_symlink_failure() {
    let home = tmp_dir("rollback-dst");
    let repo = Repo::init(&home, "demo").unwrap();
    let main_dir = PathBuf::from(repo.get_line("main").unwrap().unwrap().path);
    write_all(&main_dir.join("layr.toml"), b"[caches.sdk]\npath = \".sdk\"\nadapter = \"none\"\n");
    write_all(&main_dir.join("src.txt"), b"v1\n");
    repo.commit("main", CommitOptions { message: "init".into(), ..Default::default() }).unwrap();
    write_all(&main_dir.join(".sdk/ver.txt"), b"new-from-main");

    let child = repo.line_new_with_options("child", Some("main"), None, true).unwrap();
    let child_dir = PathBuf::from(&child.path);
    let dst_native = crate::store::cache_native_dir(&repo.project_dir, &child.name, "sdk", ".sdk");
    write_all(&dst_native.join("ver.txt"), b"existing-good-cache");

    // Make child workspace dir read-only so `install_managed_symlink` fails AFTER `dst_native` swap.
    fs::set_permissions(&child_dir, fs::Permissions::from_mode(0o555)).unwrap();
    let decl = CacheDecl { path: ".sdk".into(), adapter: "none".into(), history: None, limit_gb: None };
    let mut batch = RestoreBatch::for_snapshot(&child);
    let rep = CacheManager::adopt_from_donor_lines(&repo, &child, Some("main"), "sdk", &decl, false, false, &mut batch).unwrap();
    fs::set_permissions(&child_dir, fs::Permissions::from_mode(0o755)).unwrap();

    assert!(rep.is_none(), "adopt must fail closed when symlink install fails");
    assert_eq!(
        fs::read(dst_native.join("ver.txt")).unwrap(),
        b"existing-good-cache",
        "previous dst_native must be restored atomically on symlink failure"
    );
}

#[test]
fn active_external_cargo_lock_skips_busy_donor() {
    let home = tmp_dir("cargo-busy");
    let repo = Repo::init(&home, "demo").unwrap();
    let main_dir = PathBuf::from(repo.get_line("main").unwrap().unwrap().path);
    write_all(&main_dir.join("layr.toml"), b"[caches.cargo]\npath = \"target\"\nadapter = \"cargo\"\n");
    write_all(&main_dir.join("src/lib.rs"), b"pub fn x() -> i32 { 1 }\n");
    repo.commit("main", CommitOptions { message: "init".into(), ..Default::default() }).unwrap();

    let target = main_dir.join("target");
    write_all(&target.join("debug/deps/libdemo.rlib"), b"rlib");
    let lock_path = target.join(".cargo-lock");
    let lock_f = fs::OpenOptions::new().create(true).truncate(false).read(true).write(true).open(&lock_path).unwrap();
    lock_f.lock().unwrap();

    let decl = CacheDecl { path: "target".into(), adapter: "cargo".into(), history: None, limit_gb: None };
    let child = repo.line_new_with_options("child", Some("main"), None, true).unwrap();
    let mut batch = RestoreBatch::for_snapshot(&child);
    assert!(
        CacheManager::adopt_from_donor_lines(&repo, &child, Some("main"), "cargo", &decl, false, false, &mut batch)
            .unwrap()
            .is_none(),
        "donor with active .cargo-lock must be skipped"
    );
    drop(lock_f);
}

#[test]
fn gc_unreachable_dry_run_creates_zero_files_on_disk() {
    let home = tmp_dir("gc-dry-readonly");
    let repo = Repo::init(&home, "demo").unwrap();
    let main_dir = PathBuf::from(repo.get_line("main").unwrap().unwrap().path);
    let plat = PlatformKey::exact("linux", "x86_64", "rustc-test");

    let mut commits = Vec::new();
    for i in 0..3 {
        write_all(&main_dir.join("a.txt"), format!("{i}").as_bytes());
        commits
            .push(repo.commit("main", CommitOptions { message: format!("c{i}"), ..Default::default() }).unwrap()[0].oid.clone());
    }
    let d0 = home.join("d0");
    write_all(&d0.join("x"), b"old");
    let r0 = CacheManager::save_seed(&repo, &commits[0], "target", &d0, "none", &plat).unwrap();
    // Seed a newer cache at main's parent (`commits[1]`) so `commits[0]` is superseded and unreachable.
    let d1 = home.join("d1");
    write_all(&d1.join("x"), b"newer");
    let _r1 = CacheManager::save_seed(&repo, &commits[1], "target", &d1, "none", &plat).unwrap();
    // Create unpacked dir WITHOUT creating a `.lock` file to ensure `--dry-run` creates no lock files.
    let unpacked_dir = repo.project_dir.join("caches/_unpacked").join(r0.tree_id.to_hex());
    write_all(&unpacked_dir.join("x"), b"old");
    let orphan_line = repo.project_dir.join("caches/orphan-closed");
    write_all(&orphan_line.join("a"), b"1");
    let orphan_slot = repo.project_dir.join("caches").join(layr_core::WORK_SLOTS_DIR).join("-dead");
    write_all(&orphan_slot.join("v3-1/out"), b"2");
    write_all(&orphan_slot.join("v3-1.lock"), b"");

    let before = snapshot_tree(&repo.project_dir);
    let rep = CacheManager::gc_unreachable_with_grace(&repo, true, Duration::ZERO).unwrap();
    let after = snapshot_tree(&repo.project_dir);

    assert_eq!(before, after, "--dry-run must create and delete zero files/dirs on disk");
    assert_eq!(rep.evicted_cache_entries, 1);
    assert_eq!(rep.cleaned_unpacked_dirs, 1);
    assert_eq!(rep.removed_orphan_line_dirs, 1);
    assert_eq!(rep.removed_orphan_work_slots, 1);
}

#[cfg(unix)]
#[test]
fn cache_save_succeeds_after_adopting_unmarked_cache() {
    let home = tmp_dir("save-after-adopt");
    let repo = Repo::init(&home, "demo").unwrap();
    let main_dir = PathBuf::from(repo.get_line("main").unwrap().unwrap().path);
    write_all(
        &main_dir.join("layr.toml"),
        b"[caches.sdk]\npath = \".sdk\"\nadapter = \"none\"\n[caches.graph]\npath = \"out\"\nadapter = \"gn\"\n",
    );
    write_all(&main_dir.join("src.txt"), b"v1\n");
    let head = repo.commit("main", CommitOptions { message: "init".into(), ..Default::default() }).unwrap()[0].oid.clone();

    // Seed unmarked `.sdk` (none) and unmarked `out/` (gn, History + in_workspace) with outputs newer than src.txt.
    let old_src = SystemTime::now() - Duration::from_secs(60);
    fs::File::open(main_dir.join("src.txt")).unwrap().set_modified(old_src).unwrap();
    fs::File::open(main_dir.join("layr.toml")).unwrap().set_modified(old_src).unwrap();
    write_all(&main_dir.join(".sdk/data.bin"), b"SDK-BYTES");
    write_all(&main_dir.join("out/build.ninja"), b"build out.o: phony\n");
    write_all(&main_dir.join("out/out.o"), b"OBJ-BYTES");

    let sdk_decl = CacheDecl { path: ".sdk".into(), adapter: "none".into(), history: None, limit_gb: None };
    let gn_decl = CacheDecl { path: "out".into(), adapter: "gn".into(), history: None, limit_gb: None };
    let child = repo.line_new_with_options("child", Some("main"), None, true).unwrap();
    let child_root = PathBuf::from(&child.path);
    let mut batch = RestoreBatch::for_snapshot(&child);
    let mut sdk_rep =
        CacheManager::adopt_from_donor_lines(&repo, &child, Some("main"), "sdk", &sdk_decl, false, false, &mut batch)
            .unwrap()
            .expect("should adopt unmarked sdk");
    batch.include(&sdk_decl, &mut sdk_rep).unwrap();
    let mut gn_rep =
        CacheManager::adopt_from_donor_lines(&repo, &child, Some("main"), "graph", &gn_decl, false, false, &mut batch)
            .unwrap()
            .expect("should adopt unmarked gn graph");
    batch.include(&gn_decl, &mut gn_rep).unwrap();
    batch.finish(&child_root, &mut []).unwrap();

    // Both adopted caches must carry `meta.platform` (and `meta.graph_path` for `in_workspace()` adapters).
    let sdk_meta = crate::adapters::CacheOriginMeta::load(&sdk_rep.native_dir).unwrap().expect("sdk meta");
    let sdk_plat = PlatformKey::for_workspace("none", &child_root);
    assert!(sdk_meta.selected_for("none", &sdk_plat, Path::new(".sdk")), "sdk meta must satisfy selected_for: {sdk_meta:?}");

    let gn_meta = crate::adapters::CacheOriginMeta::load(&gn_rep.native_dir).unwrap().expect("gn meta");
    let gn_plat = PlatformKey::for_workspace("gn", &child_root);
    assert!(gn_meta.selected_for("gn", &gn_plat, Path::new("out")), "gn meta must satisfy selected_for: {gn_meta:?}");

    let mut checks = crate::adapters::node::InstallChecks::default();
    let sdk_out = CacheManager::save_declared(
        &repo,
        &child_root,
        &sdk_rep.native_dir,
        true,
        &head,
        "sdk",
        &sdk_decl,
        &sdk_plat,
        &mut checks,
    )
    .unwrap();
    assert!(matches!(sdk_out, SaveOutcome::Published(_)), "sdk save must publish after adopt: {sdk_out:?}");
    let gn_out = CacheManager::save_declared(
        &repo,
        &child_root,
        &gn_rep.native_dir,
        true,
        &head,
        "graph",
        &gn_decl,
        &gn_plat,
        &mut checks,
    )
    .unwrap();
    assert!(matches!(gn_out, SaveOutcome::Published(_)), "gn save must publish after adopt: {gn_out:?}");
}
