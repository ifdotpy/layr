use super::lockfile::{NO_LOCKFILE_SENTINEL, install_identity};
use super::{InstallChecks, NodeAdapter};
use crate::adapters::{CACHE_META_FILE, CacheAdapter, CacheOriginMeta, RelocateContext};
use crate::{CacheManager, PlatformKey, SaveOutcome};
use layr_core::{CommitOptions, Repo};
use layr_objects::{ObjectId, Tree};
use std::fs;
use std::path::{Path, PathBuf};

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(tag: &str) -> Self {
        let p = std::env::temp_dir().join(format!("layr-node-{tag}-{}", rand::random::<u64>()));
        fs::create_dir_all(&p).unwrap();
        Self(p)
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn mk_ctx(ws: &Path, nm: &Path, rel: &str) -> RelocateContext {
    RelocateContext {
        old_root: Some(ws.to_path_buf()),
        new_root: ws.to_path_buf(),
        cache_dir: nm.to_path_buf(),
        cache_rel_path: rel.to_string(),
        baseline_mtime: 1_700_000_000,
        origin: CacheOriginMeta::load(nm).unwrap(),
    }
}

#[test]
fn nested_and_intermediate_lockfile_edits_invalidate_relocate() {
    let dir = TempDirGuard::new("nested");
    let ws = dir.0.join("ws");
    let nm = ws.join("packages/web/node_modules");
    fs::create_dir_all(&nm).unwrap();
    fs::write(ws.join("package-lock.json"), b"{\"root\":1}\n").unwrap();
    fs::write(ws.join("packages/pnpm-lock.yaml"), b"lockfileVersion: '9.0'\n").unwrap();
    fs::write(ws.join("packages/web/package-lock.json"), b"{\"web\":1}\n").unwrap();

    let meta = CacheOriginMeta {
        origin_root: Some(ws.to_string_lossy().to_string()),
        adapter: "npm".into(),
        lockfile_hash: Some(install_identity("npm", &ws, Some(Path::new("packages/web/node_modules"))).unwrap()),
        ..Default::default()
    };
    meta.save(&nm).unwrap();

    let ctx = mk_ctx(&ws, &nm, "packages/web/node_modules");
    NodeAdapter("npm").relocate(&ctx).unwrap();

    // Intermediate monorepo lockfile edit invalidates
    fs::write(ws.join("packages/pnpm-lock.yaml"), b"lockfileVersion: '9.1'\n").unwrap();
    assert!(NodeAdapter("npm").relocate(&ctx).unwrap_err().to_string().contains("lockfile stale"));
    fs::write(ws.join("packages/pnpm-lock.yaml"), b"lockfileVersion: '9.0'\n").unwrap();
    NodeAdapter("npm").relocate(&ctx).unwrap();

    // Leaf subproject lockfile edit invalidates
    fs::write(ws.join("packages/web/package-lock.json"), b"{\"web\":2}\n").unwrap();
    assert!(NodeAdapter("npm").relocate(&ctx).unwrap_err().to_string().contains("lockfile stale"));
}

#[test]
fn adding_first_lockfile_invalidates_lockfile_free_cache() {
    let dir = TempDirGuard::new("first-lock");
    let ws = dir.0.join("ws");
    let nm = ws.join("packages/web/node_modules");
    fs::create_dir_all(&nm).unwrap();

    let meta = CacheOriginMeta {
        origin_root: Some(ws.to_string_lossy().to_string()),
        adapter: "npm".into(),
        lockfile_hash: Some(install_identity("npm", &ws, Some(Path::new("packages/web/node_modules"))).unwrap()),
        ..Default::default()
    };
    assert!(meta.lockfile_hash.as_deref().is_some_and(|h| h.starts_with(NO_LOCKFILE_SENTINEL)), "{meta:?}");
    meta.save(&nm).unwrap();

    let ctx = mk_ctx(&ws, &nm, "packages/web/node_modules");
    NodeAdapter("npm").relocate(&ctx).unwrap();

    fs::write(ws.join("packages/web/package-lock.json"), b"{\"v\":1}\n").unwrap();
    let err = NodeAdapter("npm").relocate(&ctx).unwrap_err().to_string();
    assert!(err.contains("lockfile stale"), "{err}");
}

#[cfg(unix)]
#[test]
fn a_linked_lockfile_or_manifest_is_refused() {
    let dir = TempDirGuard::new("symlink");
    let ws = dir.0.join("ws");
    fs::create_dir_all(ws.join("web")).unwrap();
    fs::write(ws.join("shared-lock.json"), b"{\"v\":1}\n").unwrap();
    for name in ["package-lock.json", "package.json"] {
        let link = ws.join("web").join(name);
        std::os::unix::fs::symlink("../shared-lock.json", &link).unwrap();
        let err = install_identity("npm", &ws, Some(Path::new("web/node_modules"))).unwrap_err().to_string();
        assert!(err.contains("not a regular file"), "{name}: {err}");
        fs::remove_file(link).unwrap();
    }
}

/// A lockfile's manager makes the install whatever Node alias is declared, and editing a manifest
/// without changing the lockfile keeps the identity warm. Without a lockfile, the declared alias
/// and manifests decide the identity.
#[test]
fn manifests_managers_and_ambiguous_lockfiles_decide_the_identity() {
    let dir = TempDirGuard::new("identity");
    let ws = dir.0.join("ws");
    fs::create_dir_all(&ws).unwrap();
    fs::write(ws.join("package.json"), br#"{"scripts":{"check":"echo A"}}"#).unwrap();
    let id = |alias| NodeAdapter(alias).compute_lockfile_hash(&ws);
    let no_lock_a = id("npm").unwrap();
    assert_ne!(no_lock_a, id("pnpm").unwrap(), "no lockfile: the declared manager");
    fs::write(ws.join("package.json"), br#"{"scripts":{"check":"echo B"}}"#).unwrap();
    assert_ne!(id("npm").unwrap(), no_lock_a, "no lockfile: manifest edit invalidates");
    fs::write(ws.join("package-lock.json"), b"{}").unwrap();
    let a = id("npm").unwrap();
    assert_eq!((id("node").unwrap(), id("pnpm").unwrap()), (a.clone(), a.clone()), "the lockfile's manager");
    fs::write(ws.join("package.json"), br#"{"scripts":{"check":"echo C"}}"#).unwrap();
    assert_eq!(id("npm").unwrap(), a, "with a lockfile: manifest-only edit stays warm");
    fs::rename(ws.join("package-lock.json"), ws.join("npm-shrinkwrap.json")).unwrap();
    assert_ne!(id("npm").unwrap(), a, "another lockfile");
    fs::write(ws.join("yarn.lock"), b"").unwrap();
    assert!(id("node").unwrap_err().to_string().contains("ambiguous lockfiles"));
}

#[test]
fn v223_upgrade_shrinkwrap_removal_path_repoint_and_lockless() {
    let dir = TempDirGuard::new("v223-upgrade");
    let repo = Repo::init(dir.0.join("home"), "app").unwrap();
    let ws = PathBuf::from(repo.get_line("main").unwrap().unwrap().path);
    let snap =
        |msg: &str| repo.commit("main", CommitOptions { message: msg.into(), ..Default::default() }).unwrap()[0].oid.clone();
    let restore = |line: &layr_core::LineRecord, name: &str, decl: &layr_core::CacheDecl| {
        let mut batch = crate::store::RestoreBatch::for_workspace(line);
        CacheManager::restore_for_batch_with_platform(&repo, line, name, decl, None, &[], &mut batch).unwrap()
    };
    let publish_raw = |commit: &str, name: &str, src: &Path, plat: &PlatformKey, meta: &CacheOriginMeta| {
        let _ = fs::remove_file(src.join(crate::CACHE_META_FILE));
        meta.save(src).unwrap();
        let (tree_id, bytes) = repo.pool.ingest_dir_as_cache_tree(src).unwrap();
        let rec = crate::CacheEntryRecord {
            commit_oid: commit.to_owned(),
            cache_name: name.to_owned(),
            os: plat.os.clone(),
            arch: plat.arch.clone(),
            toolchain: plat.raw().toolchain,
            format: layr_core::db::CACHE_FORMAT_TREE.into(),
            tree_id,
            baseline_mtime: 1_700_000_000,
            bytes,
            created_at: 1_700_000_000,
            last_used_at: 1_700_000_000,
        };
        CacheManager::record_entry(&repo, &rec).unwrap();
    };

    // 1. Existing v2.23.5 pnpm cache (graph_path: None, manifest-inclusive install_identity,
    //    lockfile-only lockfile_hash) warms across package.json & pnpm-workspace.yaml edits and
    //    upgrades its sidecar with graph_path + install_identity.
    let plock = b"lockfileVersion: '9.0'\n\nimporters: {}\n";
    fs::write(ws.join("pnpm-lock.yaml"), plock).unwrap();
    fs::write(ws.join("package.json"), br#"{"name":"app","scripts":{"check":"echo v1"}}"#).unwrap();
    fs::write(ws.join("pnpm-workspace.yaml"), b"packages:\n  - packages/*\n").unwrap();
    let c1 = snap("pnpm-1");
    let pnpm_plat = PlatformKey::for_workspace("pnpm", &ws);
    let pnpm_src = dir.0.join("pnpm-src");
    fs::create_dir_all(pnpm_src.join(".pnpm")).unwrap();
    fs::write(pnpm_src.join(".pnpm/lock.yaml"), plock).unwrap();
    let (lock_only_id, legacy_id) = super::installed_at("pnpm", &ws, Path::new("node_modules"), &pnpm_src)
        .map(|s| (s.inputs.v3_id, s.inputs.legacy_id))
        .unwrap();
    assert_eq!(lock_only_id, legacy_id);

    let v223_meta = CacheOriginMeta {
        version: crate::adapters::ORIGIN_VERSION,
        source_commit: Some(c1.clone()),
        obligations: Some(Default::default()),
        origin_root: Some(ws.to_string_lossy().to_string()),
        adapter: "pnpm".into(),
        platform: Some(pnpm_plat.raw()),
        graph_path: None,
        install_identity: Some("deadbeef".repeat(8)),
        lockfile_hash: Some(lock_only_id.clone()),
        baseline_mtime: 1_700_000_000,
        ..Default::default()
    };
    publish_raw(&c1, "node", &pnpm_src, &pnpm_plat, &v223_meta);
    fs::write(ws.join("package.json"), br#"{"name":"app","scripts":{"check":"echo v2"}}"#).unwrap();
    fs::write(ws.join("pnpm-workspace.yaml"), b"packages:\n  - packages/*\nnodeLinker: hoisted\n").unwrap();
    snap("pnpm-2-manifest-edit");
    let decl_node = layr_core::CacheDecl { path: "node_modules".into(), adapter: "pnpm".into(), history: None, limit_gb: None };
    let rep = restore(&repo.get_line("main").unwrap().unwrap(), "node", &decl_node);
    assert!(rep.warm_hit && !rep.cold_fallback, "v2.23.5 pnpm cache must warm across manifest edit: {rep:?}");
    let upgraded = CacheOriginMeta::load(&rep.native_dir).unwrap().unwrap();
    assert_eq!(upgraded.graph_path.as_deref(), Some(Path::new("node_modules")));
    assert_eq!(upgraded.install_identity.as_deref(), Some(lock_only_id.as_str()));

    // Live donor adoption of a v2.23.5 self-verified root install also upgrades cleanly.
    let mut donor_meta = v223_meta.clone();
    crate::store::verify_live_install_origin(&mut donor_meta, false, Path::new("node_modules"), || {
        Ok(super::installed_at("pnpm", &ws, Path::new("node_modules"), &pnpm_src).unwrap())
    })
    .unwrap();
    assert_eq!(donor_meta.graph_path.as_deref(), Some(Path::new("node_modules")));
    assert_eq!(donor_meta.install_identity.as_deref(), Some(lock_only_id.as_str()));

    // Symlinked package.json is ignored when a lockfile exists.
    #[cfg(unix)]
    {
        fs::remove_file(ws.join("package.json")).unwrap();
        std::os::unix::fs::symlink("pnpm-workspace.yaml", ws.join("package.json")).unwrap();
        assert_eq!(install_identity("pnpm", &ws, Some(Path::new("node_modules"))).unwrap(), lock_only_id);
        fs::remove_file(ws.join("package.json")).unwrap();
        fs::write(ws.join("package.json"), br#"{"name":"app"}"#).unwrap();
    }

    // 2. Repointing a monorepo package cache (`packages/a/node_modules` -> `packages/b/node_modules`)
    //    must fail closed for both v2.23.6 and v2.23.5 rows even when both share one root lockfile.
    fs::create_dir_all(ws.join("packages/a")).unwrap();
    fs::create_dir_all(ws.join("packages/b")).unwrap();
    let c_mono = snap("mono");
    let pkg_a_src = dir.0.join("pkg-a-src");
    fs::create_dir_all(pkg_a_src.join("dep")).unwrap();
    fs::write(pkg_a_src.join("dep/version"), b"A").unwrap();
    let v2236_a_meta = CacheOriginMeta {
        install_identity: Some(lock_only_id.clone()),
        lockfile_hash: Some(lock_only_id.clone()),
        ..CacheOriginMeta::verified(&c_mono, "pnpm", &pnpm_plat, Path::new("packages/a/node_modules"))
    };
    publish_raw(&c_mono, "pkg_deps", &pkg_a_src, &pnpm_plat, &v2236_a_meta);
    let decl_a =
        layr_core::CacheDecl { path: "packages/a/node_modules".into(), adapter: "pnpm".into(), history: None, limit_gb: None };
    let decl_b =
        layr_core::CacheDecl { path: "packages/b/node_modules".into(), adapter: "pnpm".into(), history: None, limit_gb: None };
    let line_mono = repo.get_line("main").unwrap().unwrap();
    assert!(restore(&line_mono, "pkg_deps", &decl_a).warm_hit, "matching graph_path warms");
    let rep_b = restore(&line_mono, "pkg_deps", &decl_b);
    assert!(
        rep_b.cold_fallback && !rep_b.warm_hit && !rep_b.preserved,
        "repointed v2.23.6 cache must go cold and not preserve A's backing dir: {rep_b:?}"
    );
    assert!(!rep_b.native_dir.join("dep/version").exists(), "B must not inherit A's dep/version");
    assert!(!ws.join("packages/b/node_modules/dep/version").exists(), "B symlink must not expose A's dep/version");
    // Save admission also rejects a directory marked with a different graph_path.
    let save_repoint = CacheManager::stage_cache(
        &repo,
        &c_mono,
        "pkg_deps",
        &pkg_a_src,
        "pnpm",
        &pnpm_plat,
        Some(&ws),
        Some(Path::new("packages/b/node_modules")),
        Some(&v2236_a_meta),
        None,
        &mut InstallChecks::default(),
    )
    .unwrap();
    assert!(matches!(&save_repoint, SaveOutcome::Skipped(s) if s.reason == crate::SkipReason::Changed), "{save_repoint:?}");
    let v2235_a_meta = CacheOriginMeta { graph_path: None, install_identity: Some("deadbeef".repeat(8)), ..v2236_a_meta };
    publish_raw(&c_mono, "pkg_deps_old", &pkg_a_src, &pnpm_plat, &v2235_a_meta);
    let rep_b_old = restore(&line_mono, "pkg_deps_old", &decl_b);
    assert!(rep_b_old.cold_fallback && !rep_b_old.warm_hit, "repointed v2.23.5 cache must go cold: {rep_b_old:?}");
    // Unmarked managed backing dir from A must also be isolated when repointed to B.
    let unmarked_backing = crate::store::cache_native_dir(&repo.project_dir, "main", "pkg_unmarked", "packages/a/node_modules");
    fs::create_dir_all(unmarked_backing.join("dep")).unwrap();
    fs::write(unmarked_backing.join("dep/version"), b"A").unwrap();
    let _ = fs::remove_file(ws.join("packages/b/node_modules"));
    let rep_unmarked = restore(&line_mono, "pkg_unmarked", &decl_b);
    assert!(!rep_unmarked.preserved && !rep_unmarked.native_dir.join("dep/version").exists());
    // Physical in-workspace dir with a mismatched graph_path must fail closed WITHOUT deleting files.
    let phys_dir = ws.join("out/Default");
    fs::create_dir_all(&phys_dir).unwrap();
    fs::write(phys_dir.join("keep.txt"), b"keep").unwrap();
    CacheOriginMeta {
        version: crate::adapters::ORIGIN_VERSION,
        adapter: "ninja".into(),
        platform: Some(PlatformKey::for_workspace("ninja", &ws).raw()),
        graph_path: Some(PathBuf::from("out/Other")),
        ..Default::default()
    }
    .save(&phys_dir)
    .unwrap();
    let decl_ninja = layr_core::CacheDecl { path: "out/Default".into(), adapter: "ninja".into(), history: None, limit_gb: None };
    let mut batch_phys = crate::store::RestoreBatch::for_workspace(&line_mono);
    assert!(
        CacheManager::restore_for_batch_with_platform(&repo, &line_mono, "gn", &decl_ninja, None, &[], &mut batch_phys).is_err()
    );
    assert!(phys_dir.join("keep.txt").is_file(), "physical directory must never be deleted on path mismatch");
    let _ = fs::remove_dir_all(ws.join("out"));

    // Live fork adoption (`adopt_live`) of a restored npm workspace with a `link: true` package
    // must preserve the warm install even after clone rewrote workspace links to the destination.
    #[cfg(unix)]
    {
        let _ = fs::remove_dir_all(ws.join("node_modules"));
        let _ = fs::remove_dir_all(ws.join("packages"));
        let _ = fs::remove_file(ws.join("pnpm-lock.yaml"));
        let _ = fs::remove_file(ws.join("pnpm-workspace.yaml"));
        fs::create_dir_all(ws.join("packages/local-pkg")).unwrap();
        fs::write(ws.join("packages/local-pkg/package.json"), r#"{"name":"local-pkg","version":"1.0.0"}"#).unwrap();
        let ws_lock = br#"{"lockfileVersion":3,"packages":{"":{"name":"root"},"packages/local-pkg":{"name":"local-pkg","version":"1.0.0"},"node_modules/local-pkg":{"resolved":"packages/local-pkg","link":true}}}"#;
        fs::write(ws.join("package-lock.json"), ws_lock).unwrap();
        let c_link = snap("npm-link-ws");
        let npm_plat = PlatformKey::for_workspace("npm", &ws);
        let nm_src = dir.0.join("npm-link-src");
        fs::create_dir_all(&nm_src).unwrap();
        fs::write(nm_src.join(".package-lock.json"), ws_lock).unwrap();
        std::os::unix::fs::symlink(ws.join("packages/local-pkg"), nm_src.join("local-pkg")).unwrap();
        let staged = super::installed_at("npm", &ws, Path::new("node_modules"), &nm_src).unwrap();
        let link_meta = CacheOriginMeta {
            origin_root: Some(ws.to_string_lossy().to_string()),
            install_identity: Some(staged.inputs.v3_id),
            lockfile_hash: Some(staged.inputs.legacy_id),
            ..CacheOriginMeta::verified(&c_link, "npm", &npm_plat, Path::new("node_modules"))
        };
        publish_raw(&c_link, "npm_ws", &nm_src, &npm_plat, &link_meta);
        let decl_npm_ws =
            layr_core::CacheDecl { path: "node_modules".into(), adapter: "npm".into(), history: None, limit_gb: None };
        let line_a = repo.line_new("line-a", Some(&c_link), None).unwrap();
        let rep_a = restore(&line_a, "npm_ws", &decl_npm_ws);
        assert!(rep_a.warm_hit && !rep_a.cold_fallback, "restore into line-a must warm: {rep_a:?}");
        let line_b = repo.line_new("line-b", Some(&c_link), None).unwrap();
        let (a_root, b_root) = (PathBuf::from(&line_a.path), PathBuf::from(&line_b.path));
        // Simulate native/FUSE live fork clone where copied workspace links point to `b_root`.
        let b_clone = b_root.join("node_modules");
        layr_objects::reflink::reflink_dir_no_replace(&rep_a.native_dir, &b_clone).unwrap();
        fs::remove_file(b_clone.join("local-pkg")).unwrap();
        std::os::unix::fs::symlink(b_root.join("packages/local-pkg"), b_clone.join("local-pkg")).unwrap();
        let mut batch = crate::store::RestoreBatch::for_workspace(&line_a);
        let rep_adopt = CacheManager::adopt_or_restore(
            &repo,
            "line-b",
            "npm_ws",
            &decl_npm_ws,
            Some((&b_clone, &a_root)),
            &b_root,
            &mut batch,
            None::<fn(&mut crate::store::RestoreBatch) -> anyhow::Result<crate::MaterializeReport>>,
        )
        .unwrap()
        .unwrap();
        assert!(rep_adopt.preserved, "live fork of restored npm link:true workspace must preserve: {rep_adopt:?}");
    }

    // 3. Deleting `npm-shrinkwrap.json` beside an unchanged `package-lock.json` must fail closed
    //    for both newly saved v2.23.6 rows and v2.23.5 rows (same-dir and recordless live donor).
    let _ = fs::remove_dir_all(ws.join("node_modules"));
    let _ = fs::remove_dir_all(ws.join("packages"));
    let _ = fs::remove_file(ws.join("pnpm-lock.yaml"));
    let _ = fs::remove_file(ws.join("pnpm-workspace.yaml"));
    let npm_lock =
        |v: &str| format!(r#"{{"lockfileVersion":3,"packages":{{"":{{"name":"app"}},"node_modules/dep":{{"version":"{v}"}}}}}}"#);
    fs::write(ws.join("npm-shrinkwrap.json"), npm_lock("2.0.0")).unwrap();
    fs::write(ws.join("package-lock.json"), npm_lock("1.0.0")).unwrap();
    let c_sw1 = snap("sw-both");
    let npm_plat = PlatformKey::for_workspace("npm", &ws);
    let sw_src = dir.0.join("sw-src");
    fs::create_dir_all(sw_src.join("dep")).unwrap();
    fs::write(sw_src.join("dep/package.json"), r#"{"name":"dep","version":"2.0.0"}"#).unwrap();
    fs::write(sw_src.join(".package-lock.json"), npm_lock("2.0.0")).unwrap();
    let staged_sw = super::installed_at("npm", &ws, Path::new("node_modules"), &sw_src).unwrap();
    assert_eq!(staged_sw.inputs.v3_id, staged_sw.inputs.legacy_id, "v2.23.6 includes shrinkwrap in both fields");
    let sw_v2236_meta = CacheOriginMeta {
        install_identity: Some(staged_sw.inputs.v3_id.clone()),
        lockfile_hash: Some(staged_sw.inputs.legacy_id.clone()),
        ..CacheOriginMeta::verified(&c_sw1, "npm", &npm_plat, Path::new("node_modules"))
    };
    publish_raw(&c_sw1, "sw_new", &sw_src, &npm_plat, &sw_v2236_meta);
    // Simulate a v2.23.5 row whose lockfile_hash hashed package-lock.json only (excluding shrinkwrap).
    let pkg_only_hash = {
        let mut h = blake3::Hasher::new();
        let bytes = npm_lock("1.0.0").into_bytes();
        h.update(b"package-lock.json").update(&[0]).update(&(bytes.len() as u64).to_le_bytes()).update(&bytes);
        h.finalize().to_hex().to_string()
    };
    let sw_v2235_meta = CacheOriginMeta {
        graph_path: None,
        install_identity: Some("deadbeef".repeat(8)),
        lockfile_hash: Some(pkg_only_hash.clone()),
        ..sw_v2236_meta
    };
    publish_raw(&c_sw1, "sw_old", &sw_src, &npm_plat, &sw_v2235_meta);

    fs::remove_file(ws.join("npm-shrinkwrap.json")).unwrap();
    snap("sw-removed");
    let decl_npm = layr_core::CacheDecl { path: "node_modules".into(), adapter: "npm".into(), history: None, limit_gb: None };
    let line_sw2 = repo.get_line("main").unwrap().unwrap();
    assert!(restore(&line_sw2, "sw_new", &decl_npm).cold_fallback, "deleting shrinkwrap must fail closed on v2.23.6 row");
    assert!(restore(&line_sw2, "sw_old", &decl_npm).cold_fallback, "deleting shrinkwrap must fail closed on v2.23.5 row");
    // Recordless manager (Bun) under a deleted ancestor shrinkwrap must fail live donor adoption too.
    fs::remove_file(ws.join("package-lock.json")).unwrap();
    fs::write(ws.join("bun.lock"), b"{}").unwrap();
    let bun_only_id = install_identity("bun", &ws, Some(Path::new("node_modules"))).unwrap();
    let mut bun_v2235 = CacheOriginMeta {
        version: crate::adapters::ORIGIN_VERSION,
        adapter: "bun".into(),
        graph_path: None,
        install_identity: Some("deadbeef".repeat(8)),
        lockfile_hash: Some(bun_only_id),
        ..Default::default()
    };
    assert!(
        crate::store::verify_live_install_origin(&mut bun_v2235, false, Path::new("node_modules"), || {
            Ok(super::installed_at("bun", &ws, Path::new("node_modules"), &sw_src).unwrap())
        })
        .is_err(),
        "recordless v2.23.5 live donor must not adopt via lockfile_hash fallback"
    );

    // 4. Lockless project invalidates on package.json and pnpm-workspace.yaml edits.
    fs::remove_file(ws.join("bun.lock")).unwrap();
    let nm = ws.join("node_modules");
    fs::create_dir_all(&nm).unwrap();
    fs::write(ws.join("package.json"), br#"{"name":"app","scripts":{"check":"echo v1"}}"#).unwrap();
    let lockless_id = install_identity("pnpm", &ws, Some(Path::new("node_modules"))).unwrap();
    CacheOriginMeta {
        version: crate::adapters::ORIGIN_VERSION,
        origin_root: Some(ws.to_string_lossy().to_string()),
        adapter: "pnpm".into(),
        install_identity: Some(lockless_id),
        lockfile_hash: Some(NO_LOCKFILE_SENTINEL.into()),
        ..Default::default()
    }
    .save(&nm)
    .unwrap();
    NodeAdapter("pnpm").relocate(&mk_ctx(&ws, &nm, "node_modules")).unwrap();
    fs::write(ws.join("package.json"), br#"{"name":"app","scripts":{"check":"echo v2"}}"#).unwrap();
    assert!(NodeAdapter("pnpm").relocate(&mk_ctx(&ws, &nm, "node_modules")).unwrap_err().to_string().contains("lockfile stale"));
    fs::write(ws.join("package.json"), br#"{"name":"app","scripts":{"check":"echo v1"}}"#).unwrap();
    NodeAdapter("pnpm").relocate(&mk_ctx(&ws, &nm, "node_modules")).unwrap();
    fs::write(ws.join("pnpm-workspace.yaml"), b"packages:\n  - a\n").unwrap();
    assert!(NodeAdapter("pnpm").relocate(&mk_ctx(&ws, &nm, "node_modules")).unwrap_err().to_string().contains("lockfile stale"));
}

#[test]
fn an_install_publishes_only_from_its_managers_record_of_the_current_lockfile() {
    let dir = TempDirGuard::new("record");
    let ws = dir.0.join("ws");
    let nm = ws.join("node_modules");
    fs::create_dir_all(nm.join(".pnpm")).unwrap();
    let rel = Path::new("node_modules");
    let installed = |alias, rel| super::installed(alias, &ws, rel, &mut InstallChecks::default()).is_some();
    let npm = br#"{"packages":{"":{},"node_modules/a":{"version":"1.0.0","integrity":"x"},"node_modules/o":{"version":"1.0.0","optional":true}}}"#;
    fs::write(ws.join("package-lock.json"), npm).unwrap();
    assert!(!installed("npm", rel), "no record");
    fs::write(
        nm.join(".package-lock.json"),
        br#"{"packages":{"node_modules/a":{"version":"1.0.0","integrity":"x","dev":false}}}"#,
    )
    .unwrap();
    assert!(!installed("npm", rel), "a record written without installing");
    fs::create_dir_all(nm.join("a")).unwrap();
    fs::write(nm.join("a/package.json"), br#"{"version":"1.0.0"}"#).unwrap();
    assert!(installed("npm", rel), "a skipped optional package and other fields");
    assert!(installed("yarn", rel), "the lockfile's manager, whatever alias is declared");
    fs::rename(ws.join("package-lock.json"), ws.join("npm-shrinkwrap.json")).unwrap();
    assert!(installed("npm", rel), "a shrinkwrap");
    fs::rename(ws.join("npm-shrinkwrap.json"), ws.join("package-lock.json")).unwrap();
    fs::write(nm.join(".package-lock.json"), br#"{"packages":{"node_modules/a":{"version":"2.0.0","integrity":"y"}}}"#).unwrap();
    assert!(!installed("npm", rel), "another version");
    fs::write(nm.join(".package-lock.json"), br#"{"packages":{}}"#).unwrap();
    assert!(!installed("npm", rel), "a missing package");
    let unversioned = br#"{"packages":{"node_modules/u":{"resolved":"u"}}}"#;
    fs::write(ws.join("package-lock.json"), unversioned).unwrap();
    fs::write(nm.join(".package-lock.json"), unversioned).unwrap();
    assert!(!installed("npm", rel), "a missing package without a recorded version");

    // `npm install --package-lock-only` moved a link to B; the installed link still names A.
    let linked = br#"{"packages":{"B":{"name":"dep","version":"2.0.0"},"node_modules/dep":{"resolved":"B","link":true}}}"#;
    fs::write(ws.join("package-lock.json"), linked).unwrap();
    fs::write(nm.join(".package-lock.json"), linked).unwrap();
    for (name, version) in [("A", "1.0.0"), ("B", "2.0.0")] {
        fs::create_dir_all(ws.join(name)).unwrap();
        fs::write(ws.join(name).join("package.json"), format!(r#"{{"name":"dep","version":"{version}"}}"#)).unwrap();
    }
    std::os::unix::fs::symlink("../A", nm.join("dep")).unwrap();
    assert!(!installed("npm", rel), "a link to another target");
    fs::remove_file(nm.join("dep")).unwrap();
    std::os::unix::fs::symlink("../B", nm.join("dep")).unwrap();
    assert!(installed("npm", rel), "the recorded link");
    fs::remove_file(nm.join("dep")).unwrap();
    std::os::unix::fs::symlink(ws.join("B"), nm.join("dep")).unwrap();
    assert!(installed("npm", rel), "a link a restore made absolute");
    fs::write(ws.join("B/package.json"), br#"{"name":"dep","version":"1.0.0"}"#).unwrap();
    assert!(!installed("npm", rel), "a target of another version");
    let tarball = br#"{"packages":{"node_modules/dep":{"version":"1.0.0","resolved":"dep.tgz"}}}"#;
    fs::write(ws.join("package-lock.json"), tarball).unwrap();
    fs::write(nm.join(".package-lock.json"), tarball).unwrap();
    assert!(!installed("npm", rel), "a link where the lockfile names a package of its version");

    fs::remove_file(ws.join("package-lock.json")).unwrap();
    let pnpm = "lockfileVersion: '9.0'\n\nimporters: {}\n";
    let lock = format!("---\nlockfileVersion: '9.0'\n\nimporters:\n  .:\n    packageManagerDependencies: {{}}\n\n---\n{pnpm}");
    fs::write(nm.join(".pnpm/lock.yaml"), pnpm).unwrap();
    let other = "lockfileVersion: '9.0'\n\nimporters:\n  .:\n    dependencies:\n      b: 1.0.0\n";
    for (lock, want) in [
        (pnpm.to_owned(), true),
        (lock.clone(), true),
        (lock.replace('\n', "\r\n"), true),
        (lock.replace("lockfileVersion: '9.0'\n\nimporters: {}", "lockfileVersion: '9.1'\n\nimporters: {}"), false),
        (format!("---\n{pnpm}---\n"), false),
        (format!("{other}---\n{pnpm}"), false),
        (format!("---\n{other}---\n{pnpm}"), false),
        (format!("{lock}---\n{pnpm}"), false),
        (format!("garbage\n---\n{pnpm}"), false),
        (lock.replacen("\n---\n", &format!("\n--- # extra\n{other}---\n"), 1), false),
        (lock.replacen("\n---\n", "\n---  \n---\n", 1), false),
    ] {
        fs::write(ws.join("pnpm-lock.yaml"), &lock).unwrap();
        assert_eq!(installed("pnpm", rel), want, "{lock:?}");
    }
    let extra = format!("{pnpm}--- # extra\n");
    fs::write(ws.join("pnpm-lock.yaml"), &extra).unwrap();
    fs::write(nm.join(".pnpm/lock.yaml"), &extra).unwrap();
    assert!(!installed("pnpm", rel), "a record of a lockfile with another document");
    fs::write(nm.join(".pnpm/lock.yaml"), pnpm).unwrap();
    fs::write(ws.join("pnpm-lock.yaml"), &lock).unwrap();
    assert!(installed("pnpm", Path::new("packages/a/node_modules")), "the root record covers a package");

    fs::remove_file(ws.join("pnpm-lock.yaml")).unwrap();
    let yarn = "# yarn lockfile v1\n\n\n\"a@^1\", a@~1:\n  version \"1.0.0\"\n  resolved \"https://r/a-1.0.0.tgz#1\"\n  dependencies:\n    resolved \"^2\"\n";
    let both = r#"{"lockfileEntries":{"a@^1":"https://r/a-1.0.0.tgz#1","a@~1":"https://r/a-1.0.0.tgz#1"}}"#;
    for (lock, record, want) in [
        (yarn.to_owned(), both, true),
        (yarn.replace('\n', "\r\n"), both, true),
        (yarn.to_owned(), r#"{"lockfileEntries":{"a@^1":"https://r/a-1.0.0.tgz#1"}}"#, false),
        (yarn.replace('\n', "\r\n"), r#"{"lockfileEntries":{"a@^1":"https://r/a-1.0.0.tgz#1"}}"#, false),
        (
            yarn.to_owned(),
            r#"{"lockfileEntries":{"a@^1":"https://r/a-1.0.0.tgz#1","a@~1":"https://r/a-1.0.0.tgz#1","b@1":""}}"#,
            false,
        ),
        (yarn.to_owned(), "{", false),
        (yarn.replace("a@~1:", "a@~1"), both, false),
        (yarn.replace("# yarn lockfile v1", "# yarn lockfile"), both, false),
        (BERRY.into(), "{", true),
        ("__metadata:\r\n  version: 8\r\n".into(), "{", true),
        (format!("__metadata:\n  version: 8\n\n{yarn}"), both, false),
        (yarn.replace("  dependencies:", "  resolved \"https://r/a-1.0.0.tgz#1\"\n  dependencies:"), both, false),
        (yarn.replace("\"a@^1\", a@~1:", "\"a@^1, a@~1:"), both, false),
        (
            r#"# yarn lockfile v1

"dep@file:./A\"B.tgz", dep@x:
  version "1.0.0"
  resolved "file:./A\"B.tgz#1"
"#
            .into(),
            r#"{"lockfileEntries":{"dep@file:./A\"B.tgz":"file:./A\"B.tgz#1","dep@x":"file:./A\"B.tgz#1"}}"#,
            true,
        ),
        ("__metadata:\n".into(), "{", false),
        ("garbage\n__metadata:\n  version: 8\n".into(), "{", false),
        (format!("{yarn}__metadata:\n"), both, false),
        (format!("{yarn}  ???\n"), both, false),
        (format!("{yarn}\n{}", yarn.split_once("\n\n\n").unwrap().1), both, false),
        (yarn.replace("\"a@^1\", a@~1:\n", ""), both, false),
        (
            "# yarn lockfile v1\n\n\"dep@file:./A, B.tgz\":\n  version \"1.0.0\"\n  resolved \"file:./A, B.tgz#1\"\n".into(),
            r#"{"lockfileEntries":{"dep@file:./A, B.tgz":"file:./A, B.tgz#1"}}"#,
            true,
        ),
    ] {
        fs::write(ws.join("yarn.lock"), &lock).unwrap();
        fs::write(nm.join(".yarn-integrity"), record).unwrap();
        assert_eq!(installed("yarn", rel), want, "{lock:?} {record}");
    }

    fs::remove_file(ws.join("yarn.lock")).unwrap();
    fs::write(ws.join("bun.lock"), b"{}").unwrap();
    assert!(installed("bun", rel), "Bun keeps no record");
}

/// A lockfile Yarn Berry 4.10.3 wrote with the node-modules linker.
const BERRY: &str = r#"# This file is generated by running "yarn install" inside your project.
# Manual changes might be lost - proceed with caution!

__metadata:
  version: 8
  cacheKey: 10c0

"app@workspace:.":
  version: 0.0.0-use.local
  resolution: "app@workspace:."
  dependencies:
    dep: "file:./A.tgz"
  languageName: unknown
  linkType: soft

"dep@file:./A.tgz::locator=app%40workspace%3A.":
  version: 1.0.0
  resolution: "dep@file:./A.tgz#./A.tgz::hash=77e836&locator=app%40workspace%3A."
  checksum: 10c0/6cd5
  languageName: node
  linkType: hard
"#;

/// One save batch reads the record beside a workspace root's lockfile once.
#[test]
fn a_batch_checks_a_shared_record_once() {
    let dir = TempDirGuard::new("batch");
    let ws = dir.0.join("ws");
    fs::create_dir_all(ws.join("node_modules/.pnpm")).unwrap();
    fs::write(ws.join("pnpm-lock.yaml"), "lockfileVersion: '9.0'\n").unwrap();
    fs::write(ws.join("node_modules/.pnpm/lock.yaml"), "lockfileVersion: '9.0'\n").unwrap();
    let mut checks = InstallChecks::default();
    assert!(super::installed("pnpm", &ws, Path::new("node_modules"), &mut checks).is_some());
    fs::remove_file(ws.join("node_modules/.pnpm/lock.yaml")).unwrap();
    assert!(super::installed("pnpm", &ws, Path::new("packages/a/node_modules"), &mut checks).is_some());
    assert!(super::installed("pnpm", &ws, Path::new("node_modules"), &mut InstallChecks::default()).is_none());
}

#[test]
fn malformed_non_ascii_recorded_hash_does_not_panic() {
    let dir = TempDirGuard::new("utf8-hash");
    let ws = dir.0.join("ws");
    let nm = ws.join("node_modules");
    fs::create_dir_all(&nm).unwrap();
    fs::write(ws.join("package-lock.json"), b"{\"v\":1}\n").unwrap();
    // Byte 17 lands in the middle of the 2-byte UTF-8 character 'é'.
    CacheOriginMeta { lockfile_hash: Some("0123456789abcdefé".into()), ..Default::default() }.save(&nm).unwrap();

    let err = NodeAdapter("npm").relocate(&mk_ctx(&ws, &nm, "node_modules")).unwrap_err().to_string();
    assert!(err.contains("lockfile stale"), "{err}");
}

#[test]
fn stage_cache_and_inferred_save_capture_nested_lockfile() {
    let dir = TempDirGuard::new("stage-save");
    let repo = Repo::init(dir.0.join("home"), "app").unwrap();
    let ws = PathBuf::from(repo.get_line("main").unwrap().unwrap().path);
    let nested_nm = ws.join("packages/web/node_modules");
    fs::create_dir_all(&nested_nm).unwrap();
    fs::write(ws.join("packages/web/package-lock.json"), br#"{"packages":{}}"#).unwrap();
    fs::write(nested_nm.join("ok.js"), b"module.exports = 1;\n").unwrap();
    fs::write(nested_nm.join(".package-lock.json"), br#"{"packages":{}}"#).unwrap();
    let c1 = repo.commit("main", CommitOptions { message: "c1".into(), ..Default::default() }).unwrap()[0].oid.clone();

    let read_meta = |tree_id: &ObjectId| -> CacheOriginMeta {
        let tree = Tree::decode(&repo.pool.get_blob(tree_id).unwrap()).unwrap();
        let entry = tree.entries.get(CACHE_META_FILE).expect("origin meta in tree");
        serde_json::from_slice(&repo.pool.get_blob(entry.object_id.as_ref().unwrap()).unwrap()).unwrap()
    };

    // 1. Inferred-origin ingest derives packages/web/node_modules and hashes nested lockfile.
    // A save without a workspace cannot read the install record.
    let plat = PlatformKey::for_adapter("npm");
    let unrooted = CacheManager::save_cache(&repo, &c1, "web_nm", &nested_nm, "npm", &plat, None).unwrap();
    assert!(matches!(unrooted, SaveOutcome::Skipped(_)), "{unrooted:?}");
    let saved = CacheManager::save_seed(&repo, &c1, "web_nm", &nested_nm, "npm", &plat).unwrap();
    let meta1 = read_meta(&saved.tree_id);
    assert!(meta1.lockfile_hash.as_deref().is_some_and(|h| !h.starts_with(NO_LOCKFILE_SENTINEL)), "{meta1:?}");

    // 2. A managed directory the workspace path links to stages with its logical path; one the
    //    workspace path does not lead to is refused.
    let managed = dir.0.join("managed-cache");
    fs::rename(&nested_nm, &managed).unwrap();
    std::os::unix::fs::symlink(&managed, &nested_nm).unwrap();
    let stage = |src: &Path| {
        CacheManager::stage_cache(
            &repo,
            &c1,
            "web_nm",
            src,
            "npm",
            &plat,
            Some(&ws),
            Some(Path::new("packages/web/node_modules")),
            Some(&CacheOriginMeta::verified(&c1, "npm", &plat, Path::new("packages/web/node_modules"))),
            None,
            &mut InstallChecks::default(),
        )
        .unwrap()
    };
    let SaveOutcome::Published(staged) = stage(&managed) else { panic!("linked") };
    let meta2 = read_meta(&staged.tree_id);
    assert_eq!(meta1.lockfile_hash, meta2.lockfile_hash);
    let detached = dir.0.join("detached-cache");
    fs::create_dir_all(&detached).unwrap();
    fs::copy(managed.join(".package-lock.json"), detached.join(".package-lock.json")).unwrap();
    let out = stage(&detached);
    assert!(matches!(&out, SaveOutcome::Skipped(skip) if skip.reason == crate::SkipReason::Unverified), "{out:?}");

    // 3. Ambiguous managed node save without an explicit workspace-relative path fails closed
    let out = CacheManager::stage_cache(
        &repo,
        &c1,
        "web_nm",
        &managed,
        "npm",
        &plat,
        Some(&ws),
        None,
        Some(&CacheOriginMeta::verified(&c1, "npm", &plat, Path::new(""))),
        None,
        &mut InstallChecks::default(),
    )
    .unwrap();
    assert!(matches!(&out, SaveOutcome::Skipped(skip) if skip.reason == crate::SkipReason::Unverified), "{out:?}");
    let managed_backing = repo.project_dir.join("caches/main/web_nm");
    fs::create_dir_all(&managed_backing).unwrap();
    fs::write(managed_backing.join("ok.js"), b"module.exports = 1;\n").unwrap();
    let err2 = CacheManager::save_seed(&repo, &c1, "web_nm", &managed_backing, "npm", &plat).unwrap_err();
    assert!(err2.to_string().contains("workspace-relative path"), "{err2:#}");
}

#[test]
fn directory_lockfile_and_unrecognized_managed_scope_fail_closed() {
    let dir = TempDirGuard::new("dir-lock-and-scope");
    let repo = Repo::init(dir.0.join("home"), "app").unwrap();
    let ws = PathBuf::from(repo.get_line("main").unwrap().unwrap().path);
    fs::create_dir_all(ws.join("yarn.lock")).unwrap();
    let err = NodeAdapter("node").compute_lockfile_hash(&ws).unwrap_err().to_string();
    assert!(err.contains("not a regular file"), "{err}");

    fs::write(ws.join("README.md"), "ok\n").unwrap();
    let orphan_managed = repo.project_dir.join("caches/orphan-scope/web_nm");
    fs::create_dir_all(&orphan_managed).unwrap();
    fs::write(orphan_managed.join("ok.js"), b"module.exports = 1;\n").unwrap();
    let c1 = repo.commit("main", CommitOptions { message: "c1".into(), ..Default::default() }).unwrap()[0].oid.clone();
    let out = CacheManager::stage_cache(
        &repo,
        &c1,
        "web_nm",
        &orphan_managed,
        "npm",
        &PlatformKey::for_adapter("npm"),
        None,
        None,
        Some(&CacheOriginMeta::verified(&c1, "npm", &PlatformKey::for_adapter("npm"), Path::new(""))),
        None,
        &mut InstallChecks::default(),
    )
    .unwrap();
    assert!(matches!(out, SaveOutcome::Skipped(_)), "{out:?}");
}

#[test]
fn adopt_live_rejects_legacy_node_cache_missing_lockfile_hash() {
    let dir = TempDirGuard::new("adopt-legacy");
    let repo = Repo::init(dir.0.join("home"), "app").unwrap();
    let ws = PathBuf::from(repo.get_line("main").unwrap().unwrap().path);
    // Use an ungated lockfile (`yarn.lock`) and omit `platform` so this test is portable even without node/npm.
    fs::write(ws.join("yarn.lock"), b"# yarn lockfile v1\n").unwrap();
    let nm = ws.join("node_modules");
    fs::create_dir_all(&nm).unwrap();
    fs::write(nm.join("ok.js"), b"1\n").unwrap();
    CacheOriginMeta {
        origin_root: Some(ws.to_string_lossy().to_string()),
        adapter: "yarn".into(),
        platform: None,
        lockfile_hash: None,
        ..Default::default()
    }
    .save(&nm)
    .unwrap();

    let decl = layr_core::CacheDecl { path: "node_modules".into(), adapter: "yarn".into(), history: None, limit_gb: None };
    let mut batch = crate::store::RestoreBatch::default();
    let rep = CacheManager::adopt_or_restore(
        &repo,
        "child",
        "yarn",
        &decl,
        Some((&nm, &ws)),
        &ws,
        &mut batch,
        None::<fn(&mut crate::store::RestoreBatch) -> anyhow::Result<crate::MaterializeReport>>,
    )
    .unwrap()
    .unwrap();
    assert!(!rep.preserved, "legacy cache missing lockfile_hash must not be adopted: {rep:?}");
    let diag = rep.diagnostic.unwrap_or_default();
    assert!(diag.contains("missing recorded lockfile hash"), "{diag}");
    assert!(diag.len() <= 512, "diagnostic must stay <= 512 bytes: len={}", diag.len());
}

#[test]
fn marked_node_donor_requires_install_record_and_save_rejects_platform_relabel() {
    let dir = TempDirGuard::new("node-donor-and-relabel");
    let repo = Repo::init(dir.0.join("home"), "app").unwrap();
    let ws = PathBuf::from(repo.get_line("main").unwrap().unwrap().path);
    let nm = ws.join("node_modules");
    fs::create_dir_all(&nm).unwrap();
    let lock = br#"{"lockfileVersion":3,"packages":{"":{"name":"app"},"node_modules/a":{"version":"1.0.0"}}}"#;
    fs::write(ws.join("package-lock.json"), lock).unwrap();
    fs::create_dir_all(nm.join("a")).unwrap();
    fs::write(nm.join("a/package.json"), br#"{"name":"a","version":"1.0.0"}"#).unwrap();
    fs::write(nm.join(".package-lock.json"), lock).unwrap();
    let c1 = repo.commit("main", CommitOptions { message: "c1".into(), ..Default::default() }).unwrap()[0].oid.clone();
    let decl = layr_core::CacheDecl { path: "node_modules".into(), adapter: "npm".into(), history: None, limit_gb: None };
    let plat_a = PlatformKey::exact("linux", "x86_64", "v3/node-abi-115");
    let plat_b = PlatformKey::exact("linux", "x86_64", "v3/node-abi-127");

    // 1. Save with plat_a succeeds, then attempting to save the same dir under plat_b skips as Changed.
    let saved =
        CacheManager::save_declared(&repo, &ws, &nm, true, &c1, "npm", &decl, &plat_a, &mut InstallChecks::default()).unwrap();
    assert!(matches!(saved, SaveOutcome::Published(_)), "{saved:?}");
    let relabel =
        CacheManager::save_declared(&repo, &ws, &nm, true, &c1, "npm", &decl, &plat_b, &mut InstallChecks::default()).unwrap();
    assert!(matches!(&relabel, SaveOutcome::Skipped(s) if s.reason == crate::SkipReason::Changed), "{relabel:?}");

    // 2. Tampering/removing `.package-lock.json` on a marked live donor causes adopt_or_restore to reject it.
    fs::remove_file(nm.join(".package-lock.json")).unwrap();
    let mut batch = crate::store::RestoreBatch::default();
    let rep = CacheManager::adopt_or_restore(
        &repo,
        "child",
        "npm",
        &decl,
        Some((&nm, &ws)),
        &ws,
        &mut batch,
        None::<fn(&mut crate::store::RestoreBatch) -> anyhow::Result<crate::MaterializeReport>>,
    )
    .unwrap()
    .unwrap();
    assert!(!rep.preserved, "marked donor missing .package-lock.json must not be adopted: {rep:?}");

    // 3. Escaping path in lockfile fails install check.
    let outside = dir.0.join("outside-pkg");
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("package.json"), br#"{"name":"outside","version":"1.0.0"}"#).unwrap();
    let bad_lock =
        br#"{"lockfileVersion":3,"packages":{"":{"name":"app"},"node_modules/../../outside-pkg":{"version":"1.0.0"}}}"#;
    fs::create_dir_all(&nm).unwrap();
    fs::write(ws.join("package-lock.json"), bad_lock).unwrap();
    fs::write(nm.join(".package-lock.json"), bad_lock).unwrap();
    assert!(super::installed("npm", &ws, Path::new("node_modules"), &mut InstallChecks::default()).is_none());
}

#[test]
fn legacy_npm_and_pnpm_verify_staged_modules_and_interop_identities() {
    let dir = TempDirGuard::new("legacy-node-staged");
    let ws = dir.0.join("ws");
    fs::create_dir_all(&ws).unwrap();

    // 1. Legacy npm restore into an EMPTY workspace checks `staged` packages, not `ws/node_modules`.
    let lock = br#"{"lockfileVersion":3,"packages":{"":{"name":"app"},"node_modules/dep":{"version":"1.0.0"}}}"#;
    fs::write(ws.join("package-lock.json"), lock).unwrap();
    let staged_good = dir.0.join("staged-good");
    fs::create_dir_all(staged_good.join("dep")).unwrap();
    fs::write(staged_good.join(".package-lock.json"), lock).unwrap();
    fs::write(staged_good.join("dep/package.json"), br#"{"name":"dep","version":"1.0.0"}"#).unwrap();
    assert!(
        super::installed_at("npm", &ws, Path::new("node_modules"), &staged_good).is_some(),
        "valid staged npm tree must verify even when workspace node_modules does not exist yet"
    );

    // 2. Populated workspace with dep@1 must NOT validate a corrupted staged tree holding dep@2.
    fs::create_dir_all(ws.join("node_modules/dep")).unwrap();
    fs::write(ws.join("node_modules/dep/package.json"), br#"{"name":"dep","version":"1.0.0"}"#).unwrap();
    let staged_bad = dir.0.join("staged-bad");
    fs::create_dir_all(staged_bad.join("dep")).unwrap();
    fs::write(staged_bad.join(".package-lock.json"), lock).unwrap();
    fs::write(staged_bad.join("dep/package.json"), br#"{"name":"dep","version":"2.0.0"}"#).unwrap();
    assert!(
        super::installed_at("npm", &ws, Path::new("node_modules"), &staged_bad).is_none(),
        "stale staged dep@2 must fail even when workspace node_modules has dep@1"
    );

    // 3. Legacy 2.15.x pnpm lockfile-only hash verifies cleanly alongside package.json, and symlink `.pnpm` is rejected.
    let ws2 = dir.0.join("ws-pnpm");
    fs::create_dir_all(&ws2).unwrap();
    let plock = b"lockfileVersion: '9.0'\n";
    fs::write(ws2.join("pnpm-lock.yaml"), plock).unwrap();
    fs::write(ws2.join("package.json"), br#"{"name":"app","version":"1.0.0"}"#).unwrap();
    let staged_pnpm = dir.0.join("staged-pnpm");
    fs::create_dir_all(staged_pnpm.join(".pnpm")).unwrap();
    fs::write(staged_pnpm.join(".pnpm/lock.yaml"), plock).unwrap();
    let staged_res = super::installed_at("pnpm", &ws2, Path::new("node_modules"), &staged_pnpm).unwrap();
    let (v3_id, legacy_id) = (staged_res.inputs.v3_id, staged_res.inputs.legacy_id);
    assert_eq!(v3_id, legacy_id, "with a standard lockfile, v3 identity hashes lockfiles only and matches legacy_id");
    let legacy_meta = CacheOriginMeta { version: 0, lockfile_hash: Some(legacy_id.clone()), ..Default::default() };
    legacy_meta.save(&staged_pnpm).unwrap();
    NodeAdapter("pnpm").relocate(&mk_ctx(&ws2, &staged_pnpm, "node_modules")).unwrap();
    #[cfg(unix)]
    {
        let outside = dir.0.join("outside-pnpm");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("lock.yaml"), plock).unwrap();
        let staged_esc = dir.0.join("staged-pnpm-esc");
        fs::create_dir_all(&staged_esc).unwrap();
        std::os::unix::fs::symlink(&outside, staged_esc.join(".pnpm")).unwrap();
        assert!(
            super::installed_at("pnpm", &ws2, Path::new("node_modules"), &staged_esc).is_none(),
            "symlinked .pnpm inside staged dir must be rejected"
        );
    }

    // 4. Nested npm child cache (`packages/a/node_modules`) under a root lockfile validates
    //    against staged dir (rejecting stale 2.0.0 even when workspace holds 1.0.0), and root
    //    cache restores cleanly before child is installed.
    let ws3 = dir.0.join("ws-nested");
    fs::create_dir_all(ws3.join("packages/a/node_modules/dep")).unwrap();
    let nested_lock = br#"{"lockfileVersion":3,"packages":{"":{"name":"root"},"node_modules/rootdep":{"version":"1.0.0"},"packages/a/node_modules/dep":{"version":"1.0.0"}}}"#;
    fs::write(ws3.join("package-lock.json"), nested_lock).unwrap();
    fs::write(ws3.join("packages/a/node_modules/dep/package.json"), br#"{"name":"dep","version":"1.0.0"}"#).unwrap();
    let staged_root = dir.0.join("staged-root");
    fs::create_dir_all(staged_root.join("rootdep")).unwrap();
    fs::write(staged_root.join(".package-lock.json"), nested_lock).unwrap();
    fs::write(staged_root.join("rootdep/package.json"), br#"{"name":"rootdep","version":"1.0.0"}"#).unwrap();
    assert!(
        super::installed_at("npm", &ws3, Path::new("node_modules"), &staged_root).is_some(),
        "root cache verifies its own packages before child cache is installed"
    );
    fs::create_dir_all(ws3.join("node_modules/rootdep")).unwrap();
    fs::write(ws3.join("node_modules/.package-lock.json"), nested_lock).unwrap();
    fs::write(ws3.join("node_modules/rootdep/package.json"), br#"{"name":"rootdep","version":"1.0.0"}"#).unwrap();
    let staged_child_bad = dir.0.join("staged-child-bad");
    fs::create_dir_all(staged_child_bad.join("dep")).unwrap();
    fs::write(staged_child_bad.join("dep/package.json"), br#"{"name":"dep","version":"2.0.0"}"#).unwrap();
    assert!(
        super::installed_at("npm", &ws3, Path::new("packages/a/node_modules"), &staged_child_bad).is_none(),
        "nested child staged dep@2 must fail even when workspace holds dep@1"
    );
    let staged_child_good = dir.0.join("staged-child-good");
    fs::create_dir_all(staged_child_good.join("dep")).unwrap();
    fs::write(staged_child_good.join("dep/package.json"), br#"{"name":"dep","version":"1.0.0"}"#).unwrap();
    assert!(super::installed_at("npm", &ws3, Path::new("packages/a/node_modules"), &staged_child_good).is_some());

    // 5. Intermediate symlink (`@scope -> outside`) in staged npm cache is rejected before relocation.
    #[cfg(unix)]
    {
        let ws4 = dir.0.join("ws-scope");
        fs::create_dir_all(&ws4).unwrap();
        let slock = br#"{"lockfileVersion":3,"packages":{"":{"name":"app"},"node_modules/@scope/pkg":{"version":"1.0.0"}}}"#;
        fs::write(ws4.join("package-lock.json"), slock).unwrap();
        let out_scope = dir.0.join("outside-scope");
        fs::create_dir_all(out_scope.join("pkg")).unwrap();
        fs::write(out_scope.join("pkg/package.json"), br#"{"name":"@scope/pkg","version":"1.0.0"}"#).unwrap();
        let staged_scope = dir.0.join("staged-scope");
        fs::create_dir_all(&staged_scope).unwrap();
        fs::write(staged_scope.join(".package-lock.json"), slock).unwrap();
        std::os::unix::fs::symlink(&out_scope, staged_scope.join("@scope")).unwrap();
        assert!(
            super::installed_at("npm", &ws4, Path::new("node_modules"), &staged_scope).is_none(),
            "intermediate symlink @scope in staged tree must be rejected"
        );
        // Live save (`installed`) allows `node_modules` itself to be a Layr managed symlink (FUSE),
        // while still rejecting intermediate symlinks inside `node_modules`.
        let backing = dir.0.join("backing-nm");
        fs::create_dir_all(backing.join("@scope/pkg")).unwrap();
        fs::write(backing.join(".package-lock.json"), slock).unwrap();
        fs::write(backing.join("@scope/pkg/package.json"), br#"{"name":"@scope/pkg","version":"1.0.0"}"#).unwrap();
        std::os::unix::fs::symlink(&backing, ws4.join("node_modules")).unwrap();
        assert!(
            super::installed("npm", &ws4, Path::new("node_modules"), &mut InstallChecks::default()).is_some(),
            "FUSE managed-symlink node_modules root must still verify on live save"
        );
    }

    // 6. Optional dependency omitted from hidden lockfile must be absent or match lockfile version
    //    (both in staged child restore and in live workspace verification).
    let ws5 = dir.0.join("ws-opt");
    fs::create_dir_all(ws5.join("node_modules/rootdep")).unwrap();
    let opt_lock = br#"{"lockfileVersion":3,"packages":{"":{"name":"root"},"node_modules/rootdep":{"version":"1.0.0"},"packages/a/node_modules/dep":{"version":"1.0.0","optional":true}}}"#;
    let opt_hidden = br#"{"lockfileVersion":3,"packages":{"":{"name":"root"},"node_modules/rootdep":{"version":"1.0.0"}}}"#;
    fs::write(ws5.join("package-lock.json"), opt_lock).unwrap();
    fs::write(ws5.join("node_modules/.package-lock.json"), opt_hidden).unwrap();
    fs::write(ws5.join("node_modules/rootdep/package.json"), br#"{"name":"rootdep","version":"1.0.0"}"#).unwrap();
    // Absent optional dep passes both live and staged.
    let staged_opt_empty = dir.0.join("staged-opt-empty");
    fs::create_dir_all(&staged_opt_empty).unwrap();
    assert!(super::installed("npm", &ws5, Path::new("packages/a/node_modules"), &mut InstallChecks::default()).is_some());
    assert!(super::installed_at("npm", &ws5, Path::new("packages/a/node_modules"), &staged_opt_empty).is_some());
    // Wrong version 2.0.0 present on disk fails staged AND live.
    let staged_opt_bad = dir.0.join("staged-opt-bad");
    fs::create_dir_all(staged_opt_bad.join("dep")).unwrap();
    fs::write(staged_opt_bad.join("dep/package.json"), br#"{"name":"dep","version":"2.0.0"}"#).unwrap();
    assert!(
        super::installed_at("npm", &ws5, Path::new("packages/a/node_modules"), &staged_opt_bad).is_none(),
        "omitted optional dep present at wrong version in staging must be rejected"
    );
    fs::create_dir_all(ws5.join("packages/a/node_modules/dep")).unwrap();
    fs::write(ws5.join("packages/a/node_modules/dep/package.json"), br#"{"name":"dep","version":"2.0.0"}"#).unwrap();
    assert!(
        super::installed("npm", &ws5, Path::new("packages/a/node_modules"), &mut InstallChecks::default()).is_none(),
        "omitted optional dep present at wrong version in workspace must fail live admission"
    );
    // Matching version 1.0.0 passes.
    fs::write(ws5.join("packages/a/node_modules/dep/package.json"), br#"{"name":"dep","version":"1.0.0"}"#).unwrap();
    assert!(super::installed("npm", &ws5, Path::new("packages/a/node_modules"), &mut InstallChecks::default()).is_some());
}

#[test]
fn legacy_node_restore_rejects_missing_hash_absent_sidecar_and_shrinkwrap_none() {
    let dir = TempDirGuard::new("legacy-node-restore");
    let repo = Repo::init(dir.0.join("home"), "app").unwrap();
    let ws = PathBuf::from(repo.get_line("main").unwrap().unwrap().path);
    let snap =
        |msg: &str| repo.commit("main", CommitOptions { message: msg.into(), ..Default::default() }).unwrap()[0].oid.clone();
    let restore = |line: &layr_core::LineRecord, name: &str, decl: &layr_core::CacheDecl| {
        let mut batch = crate::store::RestoreBatch::for_workspace(line);
        CacheManager::restore_for_batch_with_platform(&repo, line, name, decl, None, &[], &mut batch).unwrap()
    };

    // 1. Yarn Berry: unchanged package.json, yarn.lock changes dep 1.0.0 -> 1.1.0.
    fs::write(ws.join("package.json"), br#"{"name":"app","dependencies":{"dep":"^1.0.0"}}"#).unwrap();
    let yarn_a = b"__metadata:\n  version: 8\n\"dep@npm:^1.0.0\":\n  version: 1.0.0\n";
    let yarn_b = b"__metadata:\n  version: 8\n\"dep@npm:^1.0.0\":\n  version: 1.1.0\n";
    fs::write(ws.join("yarn.lock"), yarn_a).unwrap();
    let commit_a = snap("A");
    let decl_yarn = layr_core::CacheDecl { path: "node_modules".into(), adapter: "yarn".into(), history: None, limit_gb: None };
    let platform = PlatformKey::for_workspace("yarn", &ws);
    let legacy_hash_a = super::installed("yarn", &ws, Path::new("node_modules"), &mut InstallChecks::default()).unwrap().1;

    let publish_legacy = |commit: &str, name: &str, src: &Path, meta: Option<&CacheOriginMeta>| {
        let _ = fs::remove_file(src.join(crate::CACHE_META_FILE));
        if let Some(m) = meta {
            m.save(src).unwrap();
        }
        let (tree_id, bytes) = repo.pool.ingest_dir_as_cache_tree(src).unwrap();
        let rec = crate::CacheEntryRecord {
            commit_oid: commit.to_owned(),
            cache_name: name.to_owned(),
            os: platform.os.clone(),
            arch: platform.arch.clone(),
            toolchain: platform.raw().toolchain,
            format: layr_core::db::CACHE_FORMAT_TREE.into(),
            tree_id,
            baseline_mtime: 1_700_000_000,
            bytes,
            created_at: 1_700_000_000,
            last_used_at: 1_700_000_000,
        };
        CacheManager::record_entry(&repo, &rec).unwrap();
    };
    let pkg_a = dir.0.join("yarn-pkg-a");
    fs::create_dir_all(pkg_a.join("dep")).unwrap();
    fs::write(pkg_a.join("dep/package.json"), br#"{"name":"dep","version":"1.0.0"}"#).unwrap();

    // (a) Valid legacy sidecar at A warms cleanly and upgrades sidecar to v3 install_identity.
    let valid_meta = CacheOriginMeta {
        adapter: "yarn".into(),
        version: 0,
        lockfile_hash: Some(legacy_hash_a),
        baseline_mtime: 1_700_000_000,
        ..Default::default()
    };
    publish_legacy(&commit_a, "yarn_ok", &pkg_a, Some(&valid_meta));
    let line_a = repo.get_line("main").unwrap().unwrap();
    let rep_ok = restore(&line_a, "yarn_ok", &decl_yarn);
    assert!(rep_ok.warm_hit && !rep_ok.cold_fallback, "valid legacy Yarn Berry must warm: {rep_ok:?}");
    let upgraded = CacheOriginMeta::load(&rep_ok.native_dir).unwrap().unwrap();
    assert_eq!(upgraded.version, crate::adapters::ORIGIN_VERSION);
    assert!(upgraded.install_identity.is_some());

    // Commit B updates yarn.lock only (package.json unchanged).
    let _ = fs::remove_dir_all(ws.join("node_modules"));
    fs::write(ws.join("yarn.lock"), yarn_b).unwrap();
    snap("B");
    let line_b = repo.get_line("main").unwrap().unwrap();

    // (b) Missing lockfile_hash in legacy sidecar -> cold fallback at B.
    let no_hash_meta = CacheOriginMeta {
        adapter: "yarn".into(),
        version: 0,
        lockfile_hash: None,
        baseline_mtime: 1_700_000_000,
        ..Default::default()
    };
    publish_legacy(&commit_a, "yarn_nohash", &pkg_a, Some(&no_hash_meta));
    let rep_nohash = restore(&line_b, "yarn_nohash", &decl_yarn);
    assert!(rep_nohash.cold_fallback && !rep_nohash.warm_hit, "legacy row missing lockfile_hash must go cold: {rep_nohash:?}");

    // (c) Absent sidecar in legacy tree -> cold fallback at B.
    publish_legacy(&commit_a, "yarn_nosidecar", &pkg_a, None);
    let rep_noside = restore(&line_b, "yarn_nosidecar", &decl_yarn);
    assert!(rep_noside.cold_fallback && !rep_noside.warm_hit, "legacy row without sidecar must go cold: {rep_noside:?}");

    // 2. Legacy npm-shrinkwrap.json (recorded as lockfile_hash="none" by 2.15.x): nested-to-hoisted
    //    change between A and B must go cold and never install stale nested dep@1.0.0.
    fs::remove_file(ws.join("yarn.lock")).unwrap();
    fs::create_dir_all(ws.join("packages/a")).unwrap();
    fs::write(ws.join("package.json"), br#"{"name":"root","workspaces":["packages/*"],"dependencies":{"dep":"2.0.0"}}"#).unwrap();
    fs::write(ws.join("packages/a/package.json"), br#"{"name":"a","dependencies":{"dep":"*"}}"#).unwrap();
    let sw_a = br#"{"lockfileVersion":3,"packages":{"":{"name":"root"},"node_modules/dep":{"version":"2.0.0"},"packages/a/node_modules/dep":{"version":"1.0.0"}}}"#;
    let sw_b = br#"{"lockfileVersion":3,"packages":{"":{"name":"root"},"node_modules/dep":{"version":"2.0.0"}}}"#;
    fs::write(ws.join("npm-shrinkwrap.json"), sw_a).unwrap();
    let commit_sw_a = snap("SW-A");
    let child_src = dir.0.join("sw-child-a");
    fs::create_dir_all(child_src.join("dep")).unwrap();
    fs::write(child_src.join("dep/package.json"), br#"{"name":"dep","version":"1.0.0"}"#).unwrap();
    let sw_legacy_meta = CacheOriginMeta {
        adapter: "npm".into(),
        version: 0,
        lockfile_hash: Some("none".into()),
        baseline_mtime: 1_700_000_000,
        ..Default::default()
    };
    let npm_platform = PlatformKey::for_workspace("npm", &ws);
    {
        let _ = fs::remove_file(child_src.join(crate::CACHE_META_FILE));
        sw_legacy_meta.save(&child_src).unwrap();
        let (tree_id, bytes) = repo.pool.ingest_dir_as_cache_tree(&child_src).unwrap();
        let rec = crate::CacheEntryRecord {
            commit_oid: commit_sw_a.clone(),
            cache_name: "sw_child".into(),
            os: npm_platform.os.clone(),
            arch: npm_platform.arch.clone(),
            toolchain: npm_platform.raw().toolchain,
            format: layr_core::db::CACHE_FORMAT_TREE.into(),
            tree_id,
            baseline_mtime: 1_700_000_000,
            bytes,
            created_at: 1_700_000_000,
            last_used_at: 1_700_000_000,
        };
        CacheManager::record_entry(&repo, &rec).unwrap();
    }
    fs::write(ws.join("npm-shrinkwrap.json"), sw_b).unwrap();
    fs::create_dir_all(ws.join("node_modules/dep")).unwrap();
    fs::write(ws.join("node_modules/.package-lock.json"), sw_b).unwrap();
    fs::write(ws.join("node_modules/dep/package.json"), br#"{"name":"dep","version":"2.0.0"}"#).unwrap();
    snap("SW-B");
    let line_sw_b = repo.get_line("main").unwrap().unwrap();
    let decl_child =
        layr_core::CacheDecl { path: "packages/a/node_modules".into(), adapter: "npm".into(), history: None, limit_gb: None };
    let rep_sw = restore(&line_sw_b, "sw_child", &decl_child);
    assert!(rep_sw.cold_fallback && !rep_sw.warm_hit, "legacy shrinkwrap lockfile_hash=none must go cold: {rep_sw:?}");
    assert!(!rep_sw.native_dir.join("dep").exists(), "stale nested dep@1.0.0 must not be installed");

    // 3. Deleted symlinked legacy input (npm-shrinkwrap.json -> locks/a.json with unchanged
    //    package-lock.json): a committed symlink must never match workspace absence.
    #[cfg(unix)]
    {
        let _ = fs::remove_file(ws.join("npm-shrinkwrap.json"));
        let _ = fs::remove_dir_all(ws.join("node_modules"));
        fs::create_dir_all(ws.join("locks")).unwrap();
        fs::write(ws.join("locks/a.json"), sw_a).unwrap();
        fs::write(ws.join("package-lock.json"), sw_b).unwrap();
        std::os::unix::fs::symlink("locks/a.json", ws.join("npm-shrinkwrap.json")).unwrap();
        let commit_link_a = snap("SW-LINK-A");
        // Legacy 2.15.x hashed only package-lock.json (ignoring npm-shrinkwrap.json).
        let mut h = blake3::Hasher::new();
        for p in [b"".as_slice(), b"package-lock.json", &[0], &(sw_b.len() as u64).to_le_bytes(), sw_b] {
            h.update(p);
        }
        let pkg_lock_legacy = hex::encode(h.finalize().as_bytes());
        let link_meta = CacheOriginMeta {
            adapter: "npm".into(),
            version: 0,
            lockfile_hash: Some(pkg_lock_legacy),
            baseline_mtime: 1_700_000_000,
            ..Default::default()
        };
        let _ = fs::remove_file(child_src.join(crate::CACHE_META_FILE));
        link_meta.save(&child_src).unwrap();
        let (tree_id, bytes) = repo.pool.ingest_dir_as_cache_tree(&child_src).unwrap();
        let rec = crate::CacheEntryRecord {
            commit_oid: commit_link_a,
            cache_name: "sw_link_child".into(),
            os: npm_platform.os.clone(),
            arch: npm_platform.arch.clone(),
            toolchain: npm_platform.raw().toolchain,
            format: layr_core::db::CACHE_FORMAT_TREE.into(),
            tree_id,
            baseline_mtime: 1_700_000_000,
            bytes,
            created_at: 1_700_000_000,
            last_used_at: 1_700_000_000,
        };
        CacheManager::record_entry(&repo, &rec).unwrap();

        fs::remove_file(ws.join("npm-shrinkwrap.json")).unwrap();
        fs::create_dir_all(ws.join("node_modules/dep")).unwrap();
        fs::write(ws.join("node_modules/.package-lock.json"), sw_b).unwrap();
        fs::write(ws.join("node_modules/dep/package.json"), br#"{"name":"dep","version":"2.0.0"}"#).unwrap();
        snap("SW-LINK-B");
        let line_link_b = repo.get_line("main").unwrap().unwrap();
        let rep_link = restore(&line_link_b, "sw_link_child", &decl_child);
        assert!(rep_link.cold_fallback && !rep_link.warm_hit, "deleted symlinked shrinkwrap must go cold: {rep_link:?}");
        assert!(!rep_link.native_dir.join("dep").exists(), "stale nested dep@1.0.0 must not be installed after symlink delete");
    }
}

#[test]
fn legacy_npm_and_pnpm_self_verified_without_lockfile_hash() {
    let dir = TempDirGuard::new("legacy-self-verified");
    let repo = Repo::init(dir.0.join("home"), "demo").unwrap();
    let ws = PathBuf::from(repo.get_line("main").unwrap().unwrap().path);
    let snap =
        |msg: &str| repo.commit("main", CommitOptions { message: msg.into(), ..Default::default() }).unwrap()[0].oid.clone();

    fs::create_dir_all(ws.join("packages/a")).unwrap();
    fs::write(ws.join("package.json"), br#"{"name":"root","dependencies":{"dep":"1.0.0"}}"#).unwrap();
    let lock_a = br#"{"lockfileVersion":3,"packages":{"":{"name":"root"},"node_modules/dep":{"version":"1.0.0"}}}"#;
    let lock_b = br#"{"lockfileVersion":3,"packages":{"":{"name":"root"},"node_modules/dep":{"version":"2.0.0"}}}"#;
    fs::write(ws.join("package-lock.json"), lock_a).unwrap();
    let commit_a = snap("A");

    let npm_platform = PlatformKey::for_workspace("npm", &ws);
    let root_src = dir.0.join("root-nm");
    fs::create_dir_all(root_src.join("dep")).unwrap();
    fs::write(root_src.join(".package-lock.json"), lock_a).unwrap();
    fs::write(root_src.join("dep/package.json"), br#"{"name":"dep","version":"1.0.0"}"#).unwrap();

    let publish = |commit: &str, name: &str, src: &Path, meta: Option<&CacheOriginMeta>| {
        let _ = fs::remove_file(src.join(crate::CACHE_META_FILE));
        if let Some(m) = meta {
            m.save(src).unwrap();
        }
        let (tree_id, bytes) = repo.pool.ingest_dir_as_cache_tree(src).unwrap();
        let rec = crate::CacheEntryRecord {
            commit_oid: commit.into(),
            cache_name: name.into(),
            os: npm_platform.os.clone(),
            arch: npm_platform.arch.clone(),
            toolchain: npm_platform.raw().toolchain,
            format: layr_core::db::CACHE_FORMAT_TREE.to_string(),
            tree_id,
            baseline_mtime: 1_700_000_000,
            bytes,
            created_at: 1_700_000_000,
            last_used_at: 1_700_000_000,
        };
        CacheManager::record_entry(&repo, &rec).unwrap();
    };
    let restore = |line: &layr_core::LineRecord, name: &str, decl: &layr_core::CacheDecl| {
        let mut batch = crate::store::RestoreBatch::for_workspace(line);
        CacheManager::restore_for_batch_with_platform(&repo, line, name, decl, None, &[], &mut batch).unwrap()
    };

    let decl_root = layr_core::CacheDecl { path: "node_modules".into(), adapter: "npm".into(), history: None, limit_gb: None };
    let line_a = repo.get_line("main").unwrap().unwrap();

    // 1. Standalone legacy npm cache with NO sidecar (2.14.x layout) warms via in-tree .package-lock.json and upgrades to v3.
    publish(&commit_a, "npm_nosidecar", &root_src, None);
    let rep_no = restore(&line_a, "npm_nosidecar", &decl_root);
    assert!(rep_no.warm_hit && !rep_no.cold_fallback, "self-verified legacy npm without sidecar must warm: {rep_no:?}");
    let upgraded = CacheOriginMeta::load(&rep_no.native_dir).unwrap().unwrap();
    assert_eq!(upgraded.version, crate::adapters::ORIGIN_VERSION);
    assert!(upgraded.install_identity.is_some());

    // 2. Standalone legacy npm cache with lockfile_hash: None warms cleanly via in-tree .package-lock.json.
    let no_hash = CacheOriginMeta {
        adapter: "npm".into(),
        version: 0,
        lockfile_hash: None,
        baseline_mtime: 1_700_000_000,
        ..Default::default()
    };
    publish(&commit_a, "npm_nohash", &root_src, Some(&no_hash));
    let rep_nh = restore(&line_a, "npm_nohash", &decl_root);
    assert!(rep_nh.warm_hit && !rep_nh.cold_fallback, "self-verified legacy npm missing lockfile_hash must warm: {rep_nh:?}");

    // 3. Nested npm workspace child missing lockfile_hash is NOT self-verified (record lives outside staged dir) -> cold.
    let child_src = dir.0.join("child-nm");
    fs::create_dir_all(child_src.join("dep")).unwrap();
    fs::write(child_src.join("dep/package.json"), br#"{"name":"dep","version":"1.0.0"}"#).unwrap();
    publish(&commit_a, "npm_child_nohash", &child_src, Some(&no_hash));
    let decl_child =
        layr_core::CacheDecl { path: "packages/a/node_modules".into(), adapter: "npm".into(), history: None, limit_gb: None };
    let rep_ch = restore(&line_a, "npm_child_nohash", &decl_child);
    assert!(rep_ch.cold_fallback && !rep_ch.warm_hit, "nested workspace child without lockfile_hash must stay cold: {rep_ch:?}");

    // 4. Editing package.json with unchanged lockfile keeps self-verified legacy npm cache warm.
    let _ = fs::remove_dir_all(ws.join("node_modules"));
    fs::write(ws.join("package.json"), br#"{"name":"root","dependencies":{"dep":"1.0.0"},"scripts":{"check":"true"}}"#).unwrap();
    snap("B-manifest");
    let line_b = repo.get_line("main").unwrap().unwrap();
    let rep_bm = restore(&line_b, "npm_nohash", &decl_root);
    assert!(rep_bm.warm_hit && !rep_bm.cold_fallback, "manifest-only edit with unchanged lockfile must stay warm: {rep_bm:?}");

    // 5. Drifted package-lock.json rejects self-verified legacy npm cache.
    fs::write(ws.join("package.json"), br#"{"name":"root","dependencies":{"dep":"1.0.0"}}"#).unwrap();
    fs::write(ws.join("package-lock.json"), lock_b).unwrap();
    snap("C-lock");
    let line_c = repo.get_line("main").unwrap().unwrap();
    let rep_cl = restore(&line_c, "npm_nohash", &decl_root);
    assert!(rep_cl.cold_fallback && !rep_cl.warm_hit, "changed package-lock.json must reject legacy npm cache: {rep_cl:?}");

    // 6. Ancestor lockfile drift rejects hashless nested standalone package (packages/web has its own lockfile, root lockfile changes).
    fs::create_dir_all(ws.join("packages/web")).unwrap();
    fs::write(ws.join("packages/web/package.json"), br#"{"name":"web","dependencies":{"dep":"1.0.0"}}"#).unwrap();
    fs::write(ws.join("packages/web/package-lock.json"), lock_a).unwrap();
    let commit_web_a = snap("WEB-A");
    publish(&commit_web_a, "web_npm", &root_src, None);
    let decl_web =
        layr_core::CacheDecl { path: "packages/web/node_modules".into(), adapter: "npm".into(), history: None, limit_gb: None };
    let line_wa = repo.get_line("main").unwrap().unwrap();
    assert!(restore(&line_wa, "web_npm", &decl_web).warm_hit, "unchanged ancestor + matching web lock must warm");
    let _ = fs::remove_dir_all(ws.join("packages/web/node_modules"));
    fs::write(ws.join("package-lock.json"), lock_a).unwrap(); // root lockfile changed (lock_b -> lock_a)
    snap("WEB-B");
    let line_wb = repo.get_line("main").unwrap().unwrap();
    assert!(
        restore(&line_wb, "web_npm", &decl_web).cold_fallback,
        "changed ancestor lockfile must reject hashless nested npm cache"
    );

    // 7. pnpm multi-doc: unchanged env+main doc warms; changed configDependencies env doc goes cold!
    let _ = fs::remove_file(ws.join("package-lock.json"));
    let _ = fs::remove_dir_all(ws.join("packages"));
    let pnpm_main = "lockfileVersion: '9.0'\nimporters:\n  .:\n    dependencies:\n      dep:\n        specifier: 1.0.0\n        version: 1.0.0\n";
    let pnpm_doc1 =
        format!("---\nlockfileVersion: '9.0'\nimporters:\n  .:\n    configDependencies:\n      cfg: 1.0.0\n---\n{pnpm_main}");
    let pnpm_doc2 =
        format!("---\nlockfileVersion: '9.0'\nimporters:\n  .:\n    configDependencies:\n      cfg: 2.0.0\n---\n{pnpm_main}");
    fs::write(ws.join("pnpm-lock.yaml"), &pnpm_doc1).unwrap();
    let commit_p1 = snap("PNPM-1");
    let pnpm_src = dir.0.join("pnpm-nm");
    fs::create_dir_all(pnpm_src.join(".pnpm")).unwrap();
    fs::write(pnpm_src.join(".pnpm/lock.yaml"), pnpm_main).unwrap();
    publish(&commit_p1, "pnpm_nohash", &pnpm_src, None);
    let decl_pnpm = layr_core::CacheDecl { path: "node_modules".into(), adapter: "pnpm".into(), history: None, limit_gb: None };
    let line_p1 = repo.get_line("main").unwrap().unwrap();
    assert!(restore(&line_p1, "pnpm_nohash", &decl_pnpm).warm_hit, "unchanged pnpm multi-doc without hash must warm");
    let _ = fs::remove_dir_all(ws.join("node_modules"));
    fs::write(ws.join("pnpm-lock.yaml"), &pnpm_doc2).unwrap();
    snap("PNPM-2");
    let line_p2 = repo.get_line("main").unwrap().unwrap();
    assert!(restore(&line_p2, "pnpm_nohash", &decl_pnpm).cold_fallback, "changed pnpm env-doc must reject hashless cache");

    // 8. Yarn 1 classic: unchanged lock warms; integrity-only change (same resolved URL) goes cold!
    let _ = fs::remove_file(ws.join("pnpm-lock.yaml"));
    let y_res = "https://registry.yarnpkg.com/dep/-/dep-1.0.0.tgz#abc";
    let y1 = format!("# yarn lockfile v1\n\ndep@1.0.0:\n  version \"1.0.0\"\n  resolved \"{y_res}\"\n  integrity sha512-aaa\n");
    let y2 = format!("# yarn lockfile v1\n\ndep@1.0.0:\n  version \"1.0.0\"\n  resolved \"{y_res}\"\n  integrity sha512-bbb\n");
    fs::write(ws.join("yarn.lock"), &y1).unwrap();
    let commit_y1 = snap("YARN-1");
    let yarn_src = dir.0.join("yarn-nm");
    fs::create_dir_all(&yarn_src).unwrap();
    fs::write(yarn_src.join(".yarn-integrity"), format!(r#"{{"lockfileEntries":{{"dep@1.0.0":"{y_res}"}}}}"#)).unwrap();
    publish(&commit_y1, "yarn1_nohash", &yarn_src, None);
    let decl_yarn = layr_core::CacheDecl { path: "node_modules".into(), adapter: "yarn".into(), history: None, limit_gb: None };
    let line_y1 = repo.get_line("main").unwrap().unwrap();
    assert!(restore(&line_y1, "yarn1_nohash", &decl_yarn).warm_hit, "unchanged Yarn 1 without hash must warm");
    let _ = fs::remove_dir_all(ws.join("node_modules"));
    fs::write(ws.join("yarn.lock"), &y2).unwrap();
    snap("YARN-2");
    let line_y2 = repo.get_line("main").unwrap().unwrap();
    assert!(restore(&line_y2, "yarn1_nohash", &decl_yarn).cold_fallback, "Yarn 1 integrity drift must reject hashless cache");

    // 9. `.layr-lockfile.blake3` sidecar is genuinely consumed on Yarn Berry (where self_verified == false): matching warms, stale & symlink fail.
    let berry = b"__metadata:\n  version: 8\n\"dep@npm:1.0.0\":\n  version: 1.0.0\n";
    fs::write(ws.join("yarn.lock"), berry).unwrap();
    let commit_yb = snap("BERRY-1");
    let berry_legacy_id = super::installed("yarn", &ws, Path::new("node_modules"), &mut InstallChecks::default()).unwrap().1;
    let berry_src = dir.0.join("berry-nm");
    fs::create_dir_all(&berry_src).unwrap();
    fs::write(berry_src.join(".layr-lockfile.blake3"), format!("{berry_legacy_id}\n")).unwrap();
    publish(&commit_yb, "berry_sidecar_ok", &berry_src, None);
    let line_yb = repo.get_line("main").unwrap().unwrap();
    let rep_ok = restore(&line_yb, "berry_sidecar_ok", &decl_yarn);
    assert!(
        rep_ok.warm_hit && !rep_ok.cold_fallback,
        "Yarn Berry with matching .layr-lockfile.blake3 sidecar must warm: {rep_ok:?}"
    );
    let _ = fs::remove_dir_all(ws.join("node_modules"));
    fs::write(berry_src.join(".layr-lockfile.blake3"), "0".repeat(64)).unwrap();
    publish(&commit_yb, "berry_sidecar_bad", &berry_src, None);
    assert!(restore(&line_yb, "berry_sidecar_bad", &decl_yarn).cold_fallback, "stale .layr-lockfile.blake3 must go cold");
    #[cfg(unix)]
    {
        fs::remove_file(berry_src.join(".layr-lockfile.blake3")).unwrap();
        let target = dir.0.join("ext-hash");
        fs::write(&target, format!("{berry_legacy_id}\n")).unwrap();
        std::os::unix::fs::symlink(&target, berry_src.join(".layr-lockfile.blake3")).unwrap();
        publish(&commit_yb, "berry_sidecar_link", &berry_src, None);
        assert!(
            restore(&line_yb, "berry_sidecar_link", &decl_yarn).cold_fallback,
            "symlinked .layr-lockfile.blake3 must be ignored/cold"
        );
    }

    // 10. Bun has no in-tree lockfile record (`self_verified == false`): hashless legacy cache must go cold even when bun.lock is unchanged.
    let _ = fs::remove_file(ws.join("yarn.lock"));
    fs::write(ws.join("bun.lock"), b"{ \"lockfileVersion\": 0, \"packages\": {} }\n").unwrap();
    let commit_bun = snap("BUN-1");
    let bun_src = dir.0.join("bun-nm");
    fs::create_dir_all(&bun_src).unwrap();
    publish(&commit_bun, "bun_nohash", &bun_src, None);
    let decl_bun = layr_core::CacheDecl { path: "node_modules".into(), adapter: "bun".into(), history: None, limit_gb: None };
    let line_bun = repo.get_line("main").unwrap().unwrap();
    assert!(
        restore(&line_bun, "bun_nohash", &decl_bun).cold_fallback,
        "hashless Bun cache must fail closed even on unchanged lockfile"
    );
}

#[test]
fn empty_install_dir_is_refused_by_admission_and_dir_helper() {
    let dir = TempDirGuard::new("empty-install-admit");
    let repo = Repo::init(dir.0.join("home"), "app").unwrap();
    let ws = PathBuf::from(repo.get_line("main").unwrap().unwrap().path);
    fs::write(ws.join("package.json"), r#"{"name":"app","version":"1.0.0"}"#).unwrap();
    fs::write(ws.join("package-lock.json"), r#"{"lockfileVersion":3,"packages":{"":{"name":"app"}}}"#).unwrap();
    let head = repo.commit("main", CommitOptions { message: "init".into(), ..Default::default() }).unwrap()[0].oid.clone();

    let nm = ws.join("node_modules");
    assert!(crate::nothing_to_save("npm", &nm).unwrap(), "missing dir has nothing to save");
    assert!(crate::nothing_to_save("cargo", &nm).unwrap(), "missing build-graph dir has nothing to save");
    fs::create_dir_all(nm.join(".bin")).unwrap();
    assert!(crate::nothing_to_save("npm", &nm).unwrap(), "empty install dir has nothing to save");
    assert!(crate::nothing_to_save("none", &nm).unwrap(), "empty none dir has nothing to save");
    assert!(!crate::nothing_to_save("cargo", &nm).unwrap(), "empty build-graph dir may be seeded");
    CacheOriginMeta::default().save(&nm).unwrap();
    assert!(crate::nothing_to_save("npm", &nm).unwrap(), "dir with only sidecar meta is empty");

    #[cfg(unix)]
    {
        use std::ffi::CString;
        let fifo = nm.join("pipe");
        let c = CString::new(fifo.to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        assert!(crate::nothing_to_save("npm", &nm).unwrap(), "FIFO-only dir has no ingestible content");
        fs::remove_file(&fifo).unwrap();
    }

    let plat = PlatformKey::for_workspace("npm", &ws);
    let out = CacheManager::stage_cache(
        &repo,
        &head,
        "node",
        &nm,
        "npm",
        &plat,
        Some(&ws),
        Some(Path::new("node_modules")),
        None,
        None,
        &mut InstallChecks::default(),
    )
    .unwrap();
    assert!(
        matches!(&out, SaveOutcome::Skipped(s) if s.reason == crate::SkipReason::Unverified && s.detail.as_deref().is_some_and(|d| d.contains("empty"))),
        "empty install dir must be skipped by admission, got: {out:?}"
    );

    #[cfg(unix)]
    if unsafe { libc::geteuid() } != 0 {
        use std::os::unix::fs::PermissionsExt;
        let locked = nm.join("locked");
        fs::create_dir_all(&locked).unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
        assert!(!crate::nothing_to_save("npm", &nm).unwrap(), "unreadable subdir defers to structured admission skip");
        let unreadable = CacheManager::stage_cache(
            &repo,
            &head,
            "node",
            &nm,
            "npm",
            &plat,
            Some(&ws),
            Some(Path::new("node_modules")),
            None,
            None,
            &mut InstallChecks::default(),
        )
        .unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
        fs::remove_dir_all(&locked).unwrap();
        assert!(
            matches!(&unreadable, SaveOutcome::Skipped(s) if s.reason == crate::SkipReason::Unknown),
            "unreadable subdir must produce structured skip instead of aborting, got: {unreadable:?}"
        );
    }

    fs::write(nm.join("real.txt"), b"ok").unwrap();
    assert!(!crate::nothing_to_save("npm", &nm).unwrap(), "dir with a file is non-empty");

    // Adapter-excluded subdirectories (such as Cargo `incremental/` beside `.fingerprint/`) count as empty.
    let cargo_dir = ws.join("target");
    fs::create_dir_all(cargo_dir.join("debug/.fingerprint")).unwrap();
    fs::create_dir_all(cargo_dir.join("debug/incremental/crate-1")).unwrap();
    fs::write(cargo_dir.join("debug/incremental/crate-1/dep-graph.bin"), b"ignored").unwrap();
    assert!(crate::dir_is_empty("cargo", &cargo_dir), "cargo dir with only excluded incremental/ files is empty");
    fs::write(cargo_dir.join("debug/.fingerprint/marker"), b"ok").unwrap();
    assert!(!crate::dir_is_empty("cargo", &cargo_dir), "cargo dir with non-excluded file is non-empty");
}

#[test]
fn node_relocate_rejects_symlinks_escaping_into_parent_or_caches_root() {
    let base = std::env::temp_dir().join(format!("layr-node-scope-{}", rand::random::<u64>()));
    let _ = fs::remove_dir_all(&base);
    let proj = base.join("proj");
    let ws = proj.join("lines/main");
    let cache = proj.join("caches/main/node_modules");
    let sibling_cache = proj.join("caches/other/secret.txt");
    fs::create_dir_all(&ws).unwrap();
    fs::write(ws.join("package.json"), r#"{"name":"app","version":"1.0.0"}"#).unwrap();
    fs::create_dir_all(&cache).unwrap();
    fs::create_dir_all(sibling_cache.parent().unwrap()).unwrap();
    fs::write(&sibling_cache, b"other-line-secret").unwrap();
    // Workspace contains a symlink `sibling -> ../../caches/other/secret.txt` (outside main's cache scope).
    std::os::unix::fs::symlink(&sibling_cache, ws.join("sibling")).unwrap();
    std::os::unix::fs::symlink(ws.join("sibling"), cache.join("bad_link")).unwrap();

    let id = install_identity("npm", &ws, Some(Path::new("node_modules"))).unwrap();
    let origin = CacheOriginMeta {
        version: crate::adapters::ORIGIN_VERSION,
        adapter: "npm".into(),
        install_identity: Some(id.clone()),
        lockfile_hash: Some(id),
        ..Default::default()
    };
    let ctx = RelocateContext {
        old_root: None,
        new_root: ws.clone(),
        cache_dir: cache.clone(),
        cache_rel_path: "node_modules".into(),
        baseline_mtime: layr_core::now_unix(),
        origin: Some(origin),
    };
    let err = NodeAdapter("npm").relocate(&ctx).unwrap_err();
    let _ = fs::remove_dir_all(&base);
    assert!(err.to_string().contains("escapes workspace"), "expected escape error, got: {err:#}");
}
