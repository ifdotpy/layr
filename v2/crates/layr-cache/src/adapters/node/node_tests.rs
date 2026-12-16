use super::lockfile::NO_LOCKFILE_SENTINEL;
use super::NodeAdapter;
use crate::adapters::{CacheAdapter, CacheOriginMeta, RelocateContext, CACHE_META_FILE};
use crate::{CacheManager, PlatformKey};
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

    let mut meta = CacheOriginMeta {
        origin_root: Some(ws.to_string_lossy().to_string()),
        adapter: "npm".into(),
        ..Default::default()
    };
    NodeAdapter.capture_inputs(Some(&ws), Some(Path::new("packages/web/node_modules")), &mut meta).unwrap();
    assert!(meta.lockfile_hash.is_some());
    meta.save(&nm).unwrap();

    let ctx = mk_ctx(&ws, &nm, "packages/web/node_modules");
    NodeAdapter.relocate(&ctx).unwrap();

    // Intermediate monorepo lockfile edit invalidates
    fs::write(ws.join("packages/pnpm-lock.yaml"), b"lockfileVersion: '9.1'\n").unwrap();
    assert!(NodeAdapter.relocate(&ctx).unwrap_err().to_string().contains("lockfile stale"));
    fs::write(ws.join("packages/pnpm-lock.yaml"), b"lockfileVersion: '9.0'\n").unwrap();
    NodeAdapter.relocate(&ctx).unwrap();

    // Leaf subproject lockfile edit invalidates
    fs::write(ws.join("packages/web/package-lock.json"), b"{\"web\":2}\n").unwrap();
    assert!(NodeAdapter.relocate(&ctx).unwrap_err().to_string().contains("lockfile stale"));
}

#[test]
fn adding_first_lockfile_invalidates_lockfile_free_cache() {
    let dir = TempDirGuard::new("first-lock");
    let ws = dir.0.join("ws");
    let nm = ws.join("packages/web/node_modules");
    fs::create_dir_all(&nm).unwrap();

    let mut meta = CacheOriginMeta {
        origin_root: Some(ws.to_string_lossy().to_string()),
        adapter: "npm".into(),
        ..Default::default()
    };
    NodeAdapter.capture_inputs(Some(&ws), Some(Path::new("packages/web/node_modules")), &mut meta).unwrap();
    assert_eq!(meta.lockfile_hash.as_deref(), Some(NO_LOCKFILE_SENTINEL));
    meta.save(&nm).unwrap();

    let ctx = mk_ctx(&ws, &nm, "packages/web/node_modules");
    NodeAdapter.relocate(&ctx).unwrap();

    fs::write(ws.join("packages/web/package-lock.json"), b"{\"v\":1}\n").unwrap();
    let err = NodeAdapter.relocate(&ctx).unwrap_err().to_string();
    assert!(err.contains("saved without a lockfile"), "{err}");
}

#[cfg(unix)]
#[test]
fn external_lockfile_symlink_is_rejected_while_internal_symlink_works() {
    let dir = TempDirGuard::new("symlink");
    let ws = dir.0.join("ws");
    let nm = ws.join("web/node_modules");
    fs::create_dir_all(&nm).unwrap();
    let outside = dir.0.join("outside-lock.json");
    fs::write(&outside, b"{\"secret\":true}\n").unwrap();

    std::os::unix::fs::symlink(&outside, ws.join("web/package-lock.json")).unwrap();
    let err = NodeAdapter
        .capture_inputs(Some(&ws), Some(Path::new("web/node_modules")), &mut CacheOriginMeta::default())
        .unwrap_err()
        .to_string();
    assert!(err.contains("escapes workspace root"), "{err}");

    // Replace with internal symlink: must succeed and detect target content changes
    fs::remove_file(ws.join("web/package-lock.json")).unwrap();
    fs::write(ws.join("shared-lock.json"), b"{\"v\":1}\n").unwrap();
    std::os::unix::fs::symlink("../shared-lock.json", ws.join("web/package-lock.json")).unwrap();
    let mut meta = CacheOriginMeta {
        origin_root: Some(ws.to_string_lossy().to_string()),
        adapter: "npm".into(),
        ..Default::default()
    };
    NodeAdapter.capture_inputs(Some(&ws), Some(Path::new("web/node_modules")), &mut meta).unwrap();
    meta.save(&nm).unwrap();

    let ctx = mk_ctx(&ws, &nm, "web/node_modules");
    NodeAdapter.relocate(&ctx).unwrap();
    fs::write(ws.join("shared-lock.json"), b"{\"v\":2}\n").unwrap();
    assert!(NodeAdapter.relocate(&ctx).unwrap_err().to_string().contains("lockfile stale"));
}

#[test]
fn malformed_non_ascii_sidecar_hash_does_not_panic() {
    let dir = TempDirGuard::new("utf8-hash");
    let ws = dir.0.join("ws");
    let nm = ws.join("node_modules");
    fs::create_dir_all(&nm).unwrap();
    fs::write(ws.join("package-lock.json"), b"{\"v\":1}\n").unwrap();
    // Byte 12 lands in the middle of the 2-byte UTF-8 character 'é'.
    fs::write(nm.join(".layr-lockfile.blake3"), "12345678901é\n").unwrap();

    let err = NodeAdapter.relocate(&mk_ctx(&ws, &nm, "node_modules")).unwrap_err().to_string();
    assert!(err.contains("lockfile stale"), "{err}");
}

#[test]
fn stage_cache_and_inferred_save_capture_nested_lockfile() {
    let dir = TempDirGuard::new("stage-save");
    let repo = Repo::init(&dir.0.join("home"), "app").unwrap();
    let ws = PathBuf::from(repo.get_line("main").unwrap().unwrap().path);
    let nested_nm = ws.join("packages/web/node_modules");
    fs::create_dir_all(&nested_nm).unwrap();
    fs::write(ws.join("packages/web/package-lock.json"), b"{\"v\":1}\n").unwrap();
    fs::write(nested_nm.join("ok.js"), b"module.exports = 1;\n").unwrap();
    let c1 = repo.commit("main", CommitOptions { message: "c1".into(), ..Default::default() }).unwrap()[0]
        .oid
        .clone();

    let read_meta = |tree_id: &ObjectId| -> CacheOriginMeta {
        let tree = Tree::decode(&repo.pool.get_blob(tree_id).unwrap()).unwrap();
        let entry = tree.entries.get(CACHE_META_FILE).expect("origin meta in tree");
        serde_json::from_slice(&repo.pool.get_blob(entry.object_id.as_ref().unwrap()).unwrap()).unwrap()
    };

    // 1. Inferred-origin save_cache derives packages/web/node_modules and hashes nested lockfile
    let plat = PlatformKey::for_adapter("npm");
    let saved = CacheManager::save_cache(&repo, &c1, "web_nm", &nested_nm, "npm", &plat).unwrap();
    let meta1 = read_meta(&saved.tree_id);
    assert_ne!(meta1.lockfile_hash.as_deref(), Some(NO_LOCKFILE_SENTINEL));
    assert!(meta1.lockfile_hash.is_some());

    // 2. Managed external directory staged via stage_cache with explicit logical rel path
    let managed = dir.0.join("managed-cache");
    fs::create_dir_all(&managed).unwrap();
    fs::write(managed.join("ok.js"), b"module.exports = 1;\n").unwrap();
    let staged = CacheManager::stage_cache(
        &repo, &c1, "web_nm", &managed, "npm", &plat, Some(&ws), Some(Path::new("packages/web/node_modules")),
    ).unwrap();
    let meta2 = read_meta(&staged.tree_id);
    assert_eq!(meta1.lockfile_hash, meta2.lockfile_hash);

    // 3. Ambiguous managed node save without an explicit workspace-relative path fails closed
    let err = CacheManager::stage_cache(
        &repo, &c1, "web_nm", &managed, "npm", &plat, Some(&ws), None,
    ).unwrap_err();
    assert!(err.to_string().contains("workspace-relative path"), "{err:#}");
    let managed_backing = repo.project_dir.join("caches/main/web_nm");
    fs::create_dir_all(&managed_backing).unwrap();
    fs::write(managed_backing.join("ok.js"), b"module.exports = 1;\n").unwrap();
    let err2 = CacheManager::save_cache(&repo, &c1, "web_nm", &managed_backing, "npm", &plat).unwrap_err();
    assert!(err2.to_string().contains("workspace-relative path"), "{err2:#}");
}

#[test]
fn directory_lockfile_and_unrecognized_managed_scope_fail_closed() {
    let dir = TempDirGuard::new("dir-lock-and-scope");
    let repo = Repo::init(&dir.0.join("home"), "app").unwrap();
    let ws = PathBuf::from(repo.get_line("main").unwrap().unwrap().path);
    fs::create_dir_all(ws.join("yarn.lock")).unwrap();
    let err = NodeAdapter::compute_lockfile_hash(&ws).unwrap_err().to_string();
    assert!(err.contains("not a regular file"), "{err}");

    fs::write(ws.join("README.md"), "ok\n").unwrap();
    let orphan_managed = repo.project_dir.join("caches/orphan-scope/web_nm");
    fs::create_dir_all(&orphan_managed).unwrap();
    fs::write(orphan_managed.join("ok.js"), b"module.exports = 1;\n").unwrap();
    let c1 = repo.commit("main", CommitOptions { message: "c1".into(), ..Default::default() }).unwrap()[0].oid.clone();
    let err2 = CacheManager::stage_cache(
        &repo, &c1, "web_nm", &orphan_managed, "npm", &PlatformKey::for_adapter("npm"), None, None,
    ).unwrap_err();
    assert!(err2.to_string().contains("workspace"), "{err2:#}");
}

#[test]
fn adopt_live_rejects_legacy_node_cache_missing_lockfile_hash() {
    let dir = TempDirGuard::new("adopt-legacy");
    let repo = Repo::init(&dir.0.join("home"), "app").unwrap();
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
    }.save(&nm).unwrap();

    let decl = layr_core::CacheDecl {
        path: "node_modules".into(),
        adapter: "yarn".into(),
        history: None,
        limit_gb: None,
    };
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
