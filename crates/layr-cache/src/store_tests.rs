use super::*;
use layr_objects::{GitObjKind, git_hash};

fn tmp_ws(tag: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!("layr-mtime-{tag}-{}-{}", std::process::id(), rand::random::<u32>()));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).unwrap();
    p
}

fn tracked(root: &Path, rel: &str, bytes: &[u8]) -> (String, GitOid) {
    let p = root.join(rel);
    if let Some(parent) = p.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(&p, bytes).unwrap();
    (rel.to_owned(), git_hash(GitObjKind::Blob, bytes))
}

fn set_mtime(root: &Path, rel: &str, t: SystemTime) {
    std::fs::File::options().write(true).open(root.join(rel)).unwrap().set_modified(t).unwrap();
}

/// Plan one graph of revision `w`, whose files are `blobs`, with `changed` dirty, as the Git provider
/// does. Returns the links the adapter must check because they could not be given a time.
fn plan(root: &Path, baseline: i64, blobs: Vec<(String, GitOid)>, changed: HashSet<String>) -> Vec<String> {
    let mut batch = RestoreBatch { head: Some("w".into()), dirty: changed.into_iter().collect(), ..Default::default() };
    batch.listings.insert("w".into(), blobs.into_iter().map(|(p, oid)| (p, (oid, false))).collect());
    let (unbumpable, _) = batch.prepare(History::Git(root), root, Some("w"), Some(baseline), None, None).unwrap();
    batch.restored_graph(baseline, None);
    batch.lower(root).unwrap();
    unbumpable
}

#[cfg(unix)]
#[test]
fn changed_link_bumps_tracked_target_and_never_backdates_it() {
    let root = tmp_ws("link-bump");
    let a = tracked(&root, "runtime/ui/attar-host/native-sink.js", b"export const x = 1;\n");
    let b = tracked(&root, "src/lib.rs", b"pub fn ok() {}\n");
    let link = root.join("ports/etcher/port/ui/attar-host/native-sink.js");
    std::fs::create_dir_all(link.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink("../../../../../runtime/ui/attar-host/native-sink.js", &link).unwrap();

    let baseline = layr_core::now_unix() - 60;
    let old = UNIX_EPOCH + Duration::from_secs((baseline - 10) as u64);
    set_mtime(&root, &a.0, old);
    set_mtime(&root, &b.0, old);
    let link_lstat_before = link.symlink_metadata().unwrap().modified().unwrap();

    let mut changed = HashSet::new();
    changed.insert("ports/etcher/port/ui/attar-host/native-sink.js".to_owned());
    assert!(plan(&root, baseline, vec![a.clone(), b.clone()], changed).is_empty());
    assert!(root.join(&a.0).metadata().unwrap().modified().unwrap() >= UNIX_EPOCH + Duration::from_secs((baseline + 2) as u64));
    assert_eq!(root.join(&b.0).metadata().unwrap().modified().unwrap(), old);
    assert_eq!(link.symlink_metadata().unwrap().modified().unwrap(), link_lstat_before);
    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[test]
fn dangling_changed_link_fails_closed() {
    let root = tmp_ws("dangling");
    let link = root.join("dangling.js");
    std::os::unix::fs::symlink("missing/target.js", &link).unwrap();
    let baseline = layr_core::now_unix() - 60;
    let changed = HashSet::from(["dangling.js".to_owned()]);
    assert_eq!(plan(&root, baseline, Vec::new(), changed), vec!["dangling.js"]);
    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[test]
fn external_directory_output_and_loop_links_fail_closed() {
    let root = tmp_ws("fail-closed");
    let outside = tmp_ws("outside");
    let ext_file = outside.join("secret.txt");
    std::fs::write(&ext_file, b"ext").unwrap();
    let baseline = layr_core::now_unix() - 60;
    let old = UNIX_EPOCH + Duration::from_secs((baseline - 10) as u64);
    set_mtime(&outside, "secret.txt", old);

    let check_unbumpable = |blobs: Vec<(String, GitOid)>, paths: &[&str], expect: &str| {
        let changed: HashSet<String> = paths.iter().map(|s| (*s).to_owned()).collect();
        let unbumpable = plan(&root, baseline, blobs, changed);
        assert!(unbumpable.iter().any(|u| u == expect), "expected {expect} in {unbumpable:?}");
    };

    // 1. External target
    std::os::unix::fs::symlink(&ext_file, root.join("ext_link")).unwrap();
    check_unbumpable(Vec::new(), &["ext_link"], "ext_link");
    assert_eq!(ext_file.metadata().unwrap().modified().unwrap(), old);

    // 2. Directory target (even if the directory path itself appears in `changed`)
    std::fs::create_dir_all(root.join("dir_target")).unwrap();
    std::os::unix::fs::symlink("dir_target", root.join("dir_link")).unwrap();
    let tracked_dir = ("dir_target".to_owned(), git_hash(GitObjKind::Blob, b"former-file"));
    check_unbumpable(vec![tracked_dir], &["dir_link", "dir_target"], "dir_link");

    // 3. Untracked output file target (never modified via link)
    std::fs::create_dir_all(root.join("out")).unwrap();
    let out_file = root.join("out/result");
    std::fs::write(&out_file, b"cached").unwrap();
    set_mtime(&root, "out/result", old);
    std::os::unix::fs::symlink("out/result", root.join("out_link")).unwrap();
    check_unbumpable(Vec::new(), &["out_link"], "out_link");
    assert_eq!(out_file.metadata().unwrap().modified().unwrap(), old);

    // 4. Symlink loop
    std::os::unix::fs::symlink("loop_b", root.join("loop_a")).unwrap();
    std::os::unix::fs::symlink("loop_a", root.join("loop_b")).unwrap();
    check_unbumpable(Vec::new(), &["loop_a"], "loop_a");

    // 5. Ancestor symlink rejected by descriptor-relative traversal
    std::os::unix::fs::symlink(&outside, root.join("anc_link")).unwrap();
    let rd = RootDir::open(&root).unwrap();
    assert!(set_regular_file_mtime(&rd, Path::new("anc_link/secret.txt"), SystemTime::now(), None, None).is_err());
    assert_eq!(ext_file.metadata().unwrap().modified().unwrap(), old);

    // 6-9. Chained, non-canonical `dir/..`, and trailing-slash links stay unbumpable without touching `src.rs`
    let real_src = tracked(&root, "src.rs", b"pub fn a() {}\n");
    set_mtime(&root, &real_src.0, old);
    std::fs::create_dir_all(root.join("out/b")).unwrap();
    std::os::unix::fs::symlink("../../src.rs", root.join("out/b/redirect")).unwrap();
    for (name, target) in [
        ("chain_link", "out/b/redirect"),
        ("dotdot_link", "out/b/../../src.rs"),
        ("slash_link", "src.rs/"),
        ("slash_dot_link", "src.rs/."),
    ] {
        std::os::unix::fs::symlink(target, root.join(name)).unwrap();
        check_unbumpable(vec![real_src.clone()], &[name], name);
        // `src.rs` was not bumped (it was clamped to baseline-1 as unchanged clean source, never >= baseline+2).
        assert!(
            root.join(&real_src.0).metadata().unwrap().modified().unwrap() < UNIX_EPOCH + Duration::from_secs(baseline as u64)
        );
    }

    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&outside);
}

#[cfg(unix)]
#[test]
fn unix_literal_backslash_target_is_not_normalized_to_slash() {
    let root = tmp_ws("backslash");
    let literal = tracked(&root, r"a\b", b"literal\n");
    let nested = tracked(&root, "a/b", b"nested\n");
    std::os::unix::fs::symlink(r"a\b", root.join("link")).unwrap();

    let baseline = layr_core::now_unix() - 60;
    let old = UNIX_EPOCH + Duration::from_secs((baseline - 10) as u64);
    set_mtime(&root, &literal.0, old);
    set_mtime(&root, &nested.0, old);

    let mut changed = HashSet::new();
    changed.insert("link".to_owned());
    assert!(plan(&root, baseline, vec![literal.clone(), nested.clone()], changed).is_empty());
    // `a\b` must be bumped, while `a/b`, already older than the outputs, keeps its time.
    assert!(
        root.join(&literal.0).metadata().unwrap().modified().unwrap() >= UNIX_EPOCH + Duration::from_secs((baseline + 2) as u64)
    );
    assert_eq!(root.join(&nested.0).metadata().unwrap().modified().unwrap(), old);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn missing_git_history_fails_closed() {
    let root = tmp_ws("missing-history");
    let baseline = layr_core::now_unix() - 60;
    let err = sync_workspace_source_mtimes_from_git(&root, "out", None, "w", "w", baseline, None, |_, _| Ok(())).unwrap_err();
    assert!(err.is::<crate::adapters::MtimeUnavailable>(), "expected MtimeUnavailable when history is absent, got: {err:#}");
    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[test]
fn read_only_inputs_take_timestamps() {
    use std::os::unix::fs::PermissionsExt;
    let root = tmp_ws("readonly");
    let clean = tracked(&root, "clean.rs", b"pub const C: u8 = 1;\n");
    let dirty = tracked(&root, "dirty.rs", b"pub const D: u8 = 2;\n");
    let clean_path = root.join(&clean.0);
    let dirty_path = root.join(&dirty.0);
    let baseline = layr_core::now_unix() - 60;
    let old = UNIX_EPOCH + Duration::from_secs((baseline - 10) as u64);
    set_mtime(&root, &clean.0, old);
    set_mtime(&root, &dirty.0, old);
    std::fs::set_permissions(&clean_path, std::fs::Permissions::from_mode(0o444)).unwrap();
    std::fs::set_permissions(&dirty_path, std::fs::Permissions::from_mode(0o444)).unwrap();

    let mut changed = HashSet::new();
    changed.insert(dirty.0.clone());
    assert!(plan(&root, baseline, vec![clean.clone(), dirty.clone()], changed).is_empty());
    assert!(dirty_path.metadata().unwrap().modified().unwrap() >= UNIX_EPOCH + Duration::from_secs((baseline + 2) as u64));
    assert_eq!(clean_path.metadata().unwrap().modified().unwrap(), old);

    let _ = std::fs::set_permissions(&clean_path, std::fs::Permissions::from_mode(0o644));
    let _ = std::fs::set_permissions(&dirty_path, std::fs::Permissions::from_mode(0o644));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn summarize_warnings_enforces_byte_cap_and_exact_omitted_count() {
    assert_eq!(summarize_warnings(&[]), None);

    // Single over-long UTF-8 warning must stay <= 512 bytes and never claim omitted warnings.
    let single = vec!["ж".repeat(300)];
    let s1 = summarize_warnings(&single).unwrap();
    assert!(s1.len() <= MAX_WARNING_SUMMARY_BYTES, "len={}", s1.len());
    assert!(s1.ends_with("..."), "{s1}");
    assert!(!s1.contains("more)"), "{s1}");

    // Four long Cargo corruption warnings (>512B total) must not hide an unbumpable-input warning,
    // even though both start with "invalidated".
    let cargo_cats = vec![
        format!("invalidated cargo unit a-0001: corrupted Cargo dep-info (NUL byte) in {}", "a".repeat(220)),
        format!("invalidated cargo unit b-0002: corrupted Cargo dep-info (NUL byte) in {}", "b".repeat(220)),
        format!("invalidated cargo unit c-0003: corrupted Cargo dep-info (NUL byte) in {}", "c".repeat(220)),
        format!("invalidated cargo unit d-0004: corrupted Cargo dep-info (NUL byte) in {}", "d".repeat(220)),
        "invalidated 3 units (unbumpable input 'shared/active.txt')".into(),
    ];
    let s2 = summarize_warnings(&cargo_cats).unwrap();
    assert!(s2.len() <= MAX_WARNING_SUMMARY_BYTES, "len={}", s2.len());
    assert!(s2.contains("corrupted Cargo dep-info") && s2.contains("unbumpable input 'shared/active.txt'"), "{s2}");

    // Huge warning count must stay <= 512 bytes and report exact omitted count.
    let many: Vec<String> = (0..1_000_000).map(|i| format!("unit-{i:07} invalidated")).collect();
    let s3 = summarize_warnings(&many).unwrap();
    assert!(s3.len() <= MAX_WARNING_SUMMARY_BYTES, "len={}", s3.len());
    let shown = s3.matches("invalidated").count();
    assert!(shown > 0, "{s3}");
    let expected_suffix = format!(" (+{} more)", many.len() - shown);
    assert!(s3.ends_with(&expected_suffix), "got '{s3}', expected suffix '{expected_suffix}'");
}

/// A restore gives a directory the fresh time only when its entries changed between the graph's
/// commit and HEAD: both parents of a move, each new or removed level, never a content edit.
#[test]
fn only_changed_directory_entries_bump_their_directory() {
    let root = tmp_ws("membership");
    let baseline = layr_core::now_unix() - 60;
    let old = UNIX_EPOCH + Duration::from_secs((baseline - 10) as u64);
    let head: Vec<_> =
        ["src/a", "src/b", "keep/k", "new/sub/x", "moved/r"].iter().map(|p| tracked(&root, p, p.as_bytes())).collect();
    let listing = |files: &[(String, GitOid)]| files.iter().map(|(p, oid)| (p.clone(), (*oid, false))).collect::<Listing>();
    let mut warm = listing(&head);
    warm.insert("src/a".into(), (git_hash(GitObjKind::Blob, b"before"), false));
    for p in ["new/sub/x", "moved/r"] {
        warm.remove(p);
    }
    for p in ["gone/g", "old/r"] {
        warm.insert(p.into(), (git_hash(GitObjKind::Blob, p.as_bytes()), false));
    }
    let dirs = ["", "src", "keep", "new", "new/sub", "moved"];
    for d in dirs {
        std::fs::File::open(root.join(d)).unwrap().set_modified(old).unwrap();
    }
    let mut batch = RestoreBatch { head: Some("h".into()), ..Default::default() };
    batch.listings.insert("h".into(), listing(&head));
    batch.listings.insert("w".into(), warm);
    batch.diffs.insert("w".into(), ["src/a", "gone/g", "new/sub/x", "old/r", "moved/r"].map(String::from).into());
    batch.prepare(History::Git(&root), &root, Some("w"), Some(baseline), None, None).unwrap();
    let bumped: Vec<&str> =
        dirs.into_iter().filter(|d| std::fs::metadata(root.join(d)).unwrap().modified().unwrap() > old).collect();
    assert_eq!(bumped, ["", "new", "new/sub", "moved"]);
    assert!(std::fs::metadata(root.join("src/a")).unwrap().modified().unwrap() > old);
    let _ = std::fs::remove_dir_all(&root);
}

/// Eviction removes an unpacked tree only while no row references it, checked under the write lock
/// every publisher takes: a row saved after the victims were chosen keeps its directory.
#[test]
fn unpacked_tree_of_a_saved_row_survives_eviction_cleanup() {
    let dir = tmp_ws("evict-recheck");
    let repo = Repo::init(dir.join("home"), "demo").unwrap();
    let src = dir.join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(src.join("f"), "x").unwrap();
    let rec = CacheManager::save_seed(&repo, &format!("{:040x}", 1), "c", &src, "none", &PlatformKey::current("test")).unwrap();
    let tree = rec.tree_id.to_hex();
    let unpacked = ensure_unpacked_tree(&repo, &rec.tree_id).unwrap();
    assert!(!remove_unpacked_if_unused(&repo, &tree).unwrap());
    assert!(unpacked.is_dir());
    repo.db
        .write(|tx| {
            tx.execute("DELETE FROM cache_entries", [])?;
            Ok(())
        })
        .unwrap();
    assert!(remove_unpacked_if_unused(&repo, &tree).unwrap());
    let left: Vec<_> = std::fs::read_dir(unpacked.parent().unwrap()).unwrap().map(|e| e.unwrap().file_name()).collect();
    assert!(!unpacked.exists() && left.is_empty(), "{left:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Two partial exact graphs carrying different replay times for the same input converge to the
/// verified final file time on disk, in both sidecars, and in both reports regardless of restore
/// order—both when lowered to max(P) and when a preserved live sibling retains a newer file time.
#[test]
fn two_partial_exact_graphs_share_final_replay_time() {
    let now = layr_core::now_unix();
    let p1 = (now - 10, 111_000_000u32);
    let p2 = (now - 5, 222_000_000u32);
    let orig = (now - 1, 333_000_000u32);
    let baseline = now - 60;
    for protected in [false, true] {
        for rev in [false, true] {
            let root = tmp_ws(&format!("two-replay-{protected}-{rev}"));
            let input = tracked(&root, "input", b"A");
            set_mtime(&root, "input", UNIX_EPOCH + Duration::new(orig.0 as u64, orig.1));
            let listing: Listing = [(input.0.clone(), (input.1, false))].into();
            let (d1, d2) = (root.join("g1"), root.join("g2"));
            std::fs::create_dir_all(&d1).unwrap();
            std::fs::create_dir_all(&d2).unwrap();
            let platform = PlatformKey::current("ninja-1.13.2");
            let make = |dir: &Path, path: &str, stamp: Stamp| {
                let mut m = CacheOriginMeta::verified("head", "ninja", &platform, Path::new(path));
                m.obligations.as_mut().unwrap().insert("input".into(), stamp);
                m.save(dir).unwrap();
                let mut rep = MaterializeReport::empty("line", path, dir.to_path_buf(), dir.to_path_buf());
                rep.warm_hit = true;
                rep.exact_hit = true;
                rep.platform = Some(platform.clone());
                (CacheDecl { path: path.into(), adapter: "ninja".into(), history: None, limit_gb: None }, m, rep)
            };
            let mut pair = [make(&d1, "g1", p1), make(&d2, "g2", p2)];
            if rev {
                pair.reverse();
            }
            let mut batch = RestoreBatch { head: Some("head".into()), ..Default::default() };
            batch.listings.insert("head".into(), listing);
            if protected {
                let sib = root.join("sib");
                std::fs::create_dir_all(&sib).unwrap();
                std::fs::write(sib.join("out"), "old").unwrap();
                set_mtime(&root, "sib/out", UNIX_EPOCH + Duration::from_secs((now - 30) as u64));
                batch.preserve(Some("ninja"), &sib, Some(now - 30));
            }
            for (decl, meta, rep) in &mut pair {
                batch.prepare(History::Git(&root), &root, Some("head"), Some(baseline), meta.obligations.as_ref(), None).unwrap();
                batch.restored_graph(baseline, Some(baseline));
                batch.include(decl, rep).unwrap();
            }
            let mut reports = [pair[0].2.clone(), pair[1].2.clone()];
            batch.finish(&root, &mut reports).unwrap();
            let expected = if protected { orig } else { p2 };
            let on_disk = stamp_of(std::fs::metadata(root.join("input")).unwrap().modified().unwrap());
            assert_eq!(on_disk, expected, "protected={protected} rev={rev}");
            let _ = std::fs::remove_dir_all(&root);
        }
    }
}

/// Finalization verifies regular-file type (rejecting a directory swapped in before `finish`) and
/// reads back actual disk mtime for inputs shared by an ancestor and a partial exact graph—both
/// under clock skew with a preserved sibling and after a touch between `prepare` and `finish`.
#[test]
fn restore_finish_verifies_regular_file_type_and_mixed_bump_replay_readback() {
    let now = layr_core::now_unix();
    let p_stamp = (now - 10, 111_000_000u32);
    let baseline = now - 60;
    let platform = PlatformKey::current("ninja-1.13.2");

    // 1. Pure replay swapped to a directory before `finish` must record `(0, 0)` uncertain evidence.
    for rev in [false, true] {
        let root = tmp_ws(&format!("replay-dir-swap-{rev}"));
        let input = tracked(&root, "input", b"A");
        set_mtime(&root, "input", UNIX_EPOCH + Duration::from_secs((now - 20) as u64));
        let listing: Listing = [(input.0.clone(), (input.1, false))].into();
        let (d1, d2) = (root.join("g1"), root.join("g2"));
        std::fs::create_dir_all(&d1).unwrap();
        std::fs::create_dir_all(&d2).unwrap();
        let make = |dir: &Path, path: &str, stamp: Stamp| {
            let mut m = CacheOriginMeta::verified("head", "ninja", &platform, Path::new(path));
            m.obligations.as_mut().unwrap().insert("input".into(), stamp);
            m.save(dir).unwrap();
            let mut rep = MaterializeReport::empty("line", path, dir.to_path_buf(), dir.to_path_buf());
            rep.warm_hit = true;
            rep.exact_hit = true;
            rep.platform = Some(platform.clone());
            (CacheDecl { path: path.into(), adapter: "ninja".into(), history: None, limit_gb: None }, m, rep)
        };
        let mut pair = [make(&d1, "g1", p_stamp), make(&d2, "g2", (now - 5, 222_000_000))];
        if rev {
            pair.reverse();
        }
        let mut batch = RestoreBatch { head: Some("head".into()), ..Default::default() };
        batch.listings.insert("head".into(), listing);
        for (decl, meta, rep) in &mut pair {
            batch.prepare(History::Git(&root), &root, Some("head"), Some(baseline), meta.obligations.as_ref(), None).unwrap();
            batch.restored_graph(baseline, Some(baseline));
            batch.include(decl, rep).unwrap();
        }
        std::fs::remove_file(root.join("input")).unwrap();
        std::fs::create_dir(root.join("input")).unwrap();
        let mut reports = [pair[0].2.clone(), pair[1].2.clone()];
        batch.finish(&root, &mut reports).unwrap();
        let settled = reports[0].origin.as_ref().and_then(|o| o.settled_at);
        let captured = crate::inputs::capture_obligations(
            &root,
            &batch.listings["head"],
            &crate::inputs::InputFloor::uniform((baseline, 0)),
            settled,
            None,
            false,
            100,
        )
        .unwrap();
        assert_eq!(captured.get("input"), Some(&(0, 0)), "rev={rev}");
        let _ = std::fs::remove_dir_all(&root);
    }

    // 2. Shared ancestor + partial exact input under future clock skew (with preserved sibling) or
    // touched between `prepare` and `finish` keeps the actual final disk mtime captured at save.
    for mode in ["skew", "touch"] {
        for rev in [false, true] {
            let root = tmp_ws(&format!("mixed-readback-{mode}-{rev}"));
            let input = tracked(&root, "input", b"B");
            let head_listing: Listing = [(input.0.clone(), (input.1, false))].into();
            let old_listing: Listing = [("input".into(), (git_hash(GitObjKind::Blob, b"A"), false))].into();
            if mode == "skew" {
                set_mtime(&root, "input", UNIX_EPOCH + Duration::new((now + 60) as u64, 444_000_000));
            }
            let (d_anc, d_par) = (root.join("anc"), root.join("par"));
            std::fs::create_dir_all(&d_anc).unwrap();
            std::fs::create_dir_all(&d_par).unwrap();
            let m_anc = CacheOriginMeta::verified("old", "ninja", &platform, Path::new("anc"));
            m_anc.save(&d_anc).unwrap();
            let mut m_par = CacheOriginMeta::verified("head", "ninja", &platform, Path::new("par"));
            m_par.obligations.as_mut().unwrap().insert("input".into(), p_stamp);
            m_par.save(&d_par).unwrap();
            let mk_rep = |dir: &Path, name: &str, exact: bool| {
                let mut rep = MaterializeReport::empty("line", name, dir.to_path_buf(), dir.to_path_buf());
                rep.warm_hit = true;
                rep.exact_hit = exact;
                rep.platform = Some(platform.clone());
                rep
            };
            let mut items = [
                (
                    CacheDecl { path: "anc".into(), adapter: "ninja".into(), history: None, limit_gb: None },
                    "old",
                    m_anc,
                    mk_rep(&d_anc, "anc", false),
                ),
                (
                    CacheDecl { path: "par".into(), adapter: "ninja".into(), history: None, limit_gb: None },
                    "head",
                    m_par,
                    mk_rep(&d_par, "par", true),
                ),
            ];
            if rev {
                items.reverse();
            }
            let mut batch = RestoreBatch { head: Some("head".into()), ..Default::default() };
            batch.listings.insert("head".into(), head_listing);
            batch.listings.insert("old".into(), old_listing);
            batch.diffs.insert("old".into(), ["input".to_string()].into());
            batch.diffs.insert("head".into(), HashSet::new());
            if mode == "skew" {
                let sib = root.join("sib");
                std::fs::create_dir_all(&sib).unwrap();
                std::fs::write(sib.join("out"), "old").unwrap();
                batch.preserve(Some("ninja"), &sib, Some(now - 30));
            }
            for (decl, commit, meta, rep) in &mut items {
                batch.prepare(History::Git(&root), &root, Some(commit), Some(baseline), meta.obligations.as_ref(), None).unwrap();
                batch.restored_graph(baseline, Some(baseline));
                batch.include(decl, rep).unwrap();
            }
            if mode == "touch" {
                std::thread::sleep(Duration::from_millis(20));
                let later = SystemTime::now();
                set_mtime(&root, "input", later);
            }
            let mut reports = [items[0].3.clone(), items[1].3.clone()];
            batch.finish(&root, &mut reports).unwrap();
            let on_disk = stamp_of(std::fs::metadata(root.join("input")).unwrap().modified().unwrap());
            let settled = reports[0].origin.as_ref().and_then(|o| o.settled_at);
            let captured = crate::inputs::capture_obligations(
                &root,
                &batch.listings["head"],
                &crate::inputs::InputFloor::uniform((baseline, 0)),
                settled,
                None,
                false,
                100,
            )
            .unwrap();
            assert_eq!(captured.get("input"), Some(&on_disk), "mode={mode} rev={rev}");
            let _ = std::fs::remove_dir_all(&root);
        }
    }
}

#[test]
fn is_node_overlay_mount_accepts_daemon_pods_layout_and_rejects_arbitrary_dirs() {
    let base = tmp_ws("node-overlay-layout");
    let pods_dir = base.join("mounts/pods/run-123-warm-backend");
    let merged_dir = base.join("pod-legacy/merged");
    let evil_dir = base.join("outside/target");
    std::fs::create_dir_all(&pods_dir).unwrap();
    std::fs::create_dir_all(&merged_dir).unwrap();
    std::fs::create_dir_all(base.join("pod-legacy/upper")).unwrap();
    std::fs::create_dir_all(base.join("pod-legacy/work")).unwrap();
    std::fs::create_dir_all(&evil_dir).unwrap();

    assert!(CacheManager::is_node_overlay_mount(&pods_dir));
    assert!(CacheManager::is_node_overlay_mount(&merged_dir));
    assert!(!CacheManager::is_node_overlay_mount(&evil_dir));
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn history_git_rejects_dash_prefixed_revisions() {
    let root = tmp_ws("git-rev-opt-inject");
    let h = History::Git(&root);
    assert!(h.listing("--output=/tmp/evil").is_err());
    assert!(h.diff("--output=/tmp/evil", "HEAD").is_err());
    assert!(h.diff("HEAD", "--output=/tmp/evil").is_err());
    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[test]
fn multi_cache_restore_preserves_dir_mtimes_and_rejects_future_outputs() {
    use layr_core::CommitOptions;
    let home = tmp_ws("multi-cargo-dir-mtime");
    let repo = Repo::init(&home, "demo").unwrap();
    let main_line = repo.get_line("main").unwrap().unwrap();
    let main_root = PathBuf::from(&main_line.path);
    std::fs::write(
        main_root.join("layr.toml"),
        "[caches.cargo]\npath = \"target\"\nadapter = \"cargo\"\n[caches.cargo_osr]\npath = \"osr/target\"\nadapter = \"cargo\"\n",
    ).unwrap();
    std::fs::create_dir_all(main_root.join("src")).unwrap();
    std::fs::create_dir_all(main_root.join("osr/src")).unwrap();
    std::fs::write(main_root.join("src/lib.rs"), "pub fn a() -> i32 { 1 }\n").unwrap();
    std::fs::write(main_root.join("osr/src/lib.rs"), "pub fn b() -> i32 { 2 }\n").unwrap();
    let c1 = repo.commit("main", CommitOptions { message: "c1".into(), ..Default::default() }).unwrap()[0].oid.clone();

    let past = SystemTime::now() - Duration::from_secs(60);
    let seed_target = |rel_cache: &str, with_stale_cmake: bool| {
        let dir = main_root.join(rel_cache);
        let debug = dir.join("debug");
        let out_dir = debug.join("build/pkg-0123456789abcdef/out");
        std::fs::create_dir_all(&out_dir).unwrap();
        let art = debug.join("libpkg.rlib");
        std::fs::write(&art, b"rlib").unwrap();
        std::fs::File::options().write(true).open(&art).unwrap().set_modified(past).unwrap();
        if with_stale_cmake {
            let cm = out_dir.join("CMakeCache.txt");
            std::fs::write(&cm, format!("CMAKE_HOME_DIRECTORY:INTERNAL={}\n", main_root.display())).unwrap();
            std::fs::File::options().write(true).open(&cm).unwrap().set_modified(past).unwrap();
        }
        // Set directory mtimes deepest-first to `past`.
        for d in [&out_dir, out_dir.parent().unwrap(), debug.join("build").as_path(), &debug] {
            std::fs::File::open(d).unwrap().set_modified(past).unwrap();
        }
        dir
    };

    let t1 = seed_target("target", false);
    let t2 = seed_target("osr/target", true);
    let platform = PlatformKey::for_workspace("cargo", &main_root);
    let d1 = CacheDecl { path: "target".into(), adapter: "cargo".into(), history: None, limit_gb: None };
    let d2 = CacheDecl { path: "osr/target".into(), adapter: "cargo".into(), history: None, limit_gb: None };
    CacheManager::save_seed(&repo, &c1, "cargo", &t1, "cargo", &platform).unwrap();
    CacheManager::save_seed(&repo, &c1, "cargo_osr", &t2, "cargo", &platform).unwrap();

    // Restore both caches in one RestoreBatch: cache #1 initializes `batch.fresh`, then cache #2
    // clones via `reflink_dir` and removes stale `CMakeCache.txt` inside `debug/build/.../out`.
    // Directory mtimes must stay at `past` (never bumped to `now >= fresh`).
    let forked = repo.line_new("forked", Some(&c1), None).unwrap();
    let forked_root = PathBuf::from(&forked.path);
    let mut batch = RestoreBatch::for_snapshot(&forked);
    let mut r1 = CacheManager::restore_for_batch_with_platform(&repo, &forked, "cargo", &d1, None, &[], &mut batch).unwrap();
    batch.include(&d1, &mut r1).unwrap();
    std::thread::sleep(Duration::from_millis(20));
    let mut r2 = CacheManager::restore_for_batch_with_platform(&repo, &forked, "cargo_osr", &d2, None, &[], &mut batch).unwrap();
    batch.include(&d2, &mut r2).unwrap();
    batch.finish(&forked_root, &mut [r1.clone(), r2.clone()]).unwrap();

    assert!(r1.exact_hit && !r1.cold_fallback && r1.diagnostic.is_none(), "cargo restore failed: {r1:?}");
    assert!(r2.exact_hit && !r2.cold_fallback && r2.diagnostic.is_none(), "cargo_osr restore failed: {r2:?}");
    assert!(
        !r2.native_dir.join("debug/build/pkg-0123456789abcdef/out/CMakeCache.txt").exists(),
        "stale CMakeCache.txt should be removed"
    );
    assert_eq!(
        std::fs::metadata(r2.native_dir.join("debug")).unwrap().modified().unwrap(),
        past,
        "debug dir mtime must be preserved"
    );
    assert!(
        std::fs::metadata(forked_root.join("src")).unwrap().modified().unwrap() < past,
        "clean workspace subdir must be lowered"
    );

    // Genuine future-dated cached output file must still fail closed (`ahead of the local clock`
    // during relocation, and `not older than this machine's clock` in `settle_restored_outputs`).
    let future = SystemTime::now() + Duration::from_secs(120);
    let fut_file = t2.join("debug/future.rlib");
    std::fs::write(&fut_file, b"future").unwrap();
    std::fs::File::options().write(true).open(&fut_file).unwrap().set_modified(future).unwrap();
    std::fs::write(main_root.join("osr/src/lib.rs"), "pub fn b() -> i32 { 3 }\n").unwrap();
    let c2 = repo.commit("main", CommitOptions { message: "c2".into(), ..Default::default() }).unwrap()[0].oid.clone();
    CacheManager::save_seed(&repo, &c2, "cargo_osr", &t2, "cargo", &platform).unwrap();

    let fut_line = repo.line_new("future-check", Some(&c2), None).unwrap();
    let mut fut_batch = RestoreBatch::for_snapshot(&fut_line);
    let fut_rep =
        CacheManager::restore_for_batch_with_platform(&repo, &fut_line, "cargo_osr", &d2, None, &[], &mut fut_batch).unwrap();
    assert!(
        !fut_rep.warm_hit
            && fut_rep.cold_fallback
            && fut_rep.diagnostic.as_deref().is_some_and(|d| d.contains("ahead of the local clock")),
        "future-dated cached output must fail closed: {fut_rep:?}"
    );
    let settle_err = settle_restored_outputs(&t2, Vec::new(), SystemTime::now(), &BTreeMap::new()).unwrap_err();
    assert!(
        settle_err.to_string().contains("is not older than this machine's clock"),
        "settle_restored_outputs must still reject output >= fresh: {settle_err}"
    );
    let _ = std::fs::remove_dir_all(&home);
}

#[cfg(unix)]
#[test]
fn set_dir_mtime_maps_symlinked_ancestor_invalid_input_to_ok_without_aborting_restore() {
    let root = tmp_ws("dir-mtime-sym-anc");
    let outside = tmp_ws("dir-mtime-outside");
    let ext_sub = outside.join("sub");
    std::fs::create_dir_all(&ext_sub).unwrap();
    let now = layr_core::now_unix();
    let expected = UNIX_EPOCH + Duration::from_secs((now - 10) as u64);
    let target = UNIX_EPOCH + Duration::from_secs((now - 60) as u64);
    std::fs::File::open(&ext_sub).unwrap().set_modified(expected).unwrap();
    std::os::unix::fs::symlink(&outside, root.join("anc")).unwrap();

    // Direct call on symlinked ancestor must map InvalidInput to Ok(()) and leave external dir untouched.
    let rd = RootDir::open(&root).unwrap();
    set_dir_mtime(&rd, Path::new("anc/sub"), target, expected).unwrap();
    assert_eq!(std::fs::metadata(&ext_sub).unwrap().modified().unwrap(), expected);

    // RestoreBatch::finish with a symlinked ancestor in clean_dirs must still complete and save stamps.
    let cache_dir = root.join("g1");
    std::fs::create_dir_all(&cache_dir).unwrap();
    let platform = PlatformKey::current("ninja-1.13.2");
    let meta = CacheOriginMeta::verified("head", "ninja", &platform, Path::new("g1"));
    let mut rep = MaterializeReport::empty("line", "g1", cache_dir.clone(), cache_dir.clone());
    rep.warm_hit = true;
    rep.exact_hit = true;
    rep.platform = Some(platform);
    let mut batch =
        RestoreBatch { head: Some("head".into()), clean_dirs: Some(vec![("anc/sub".into(), expected)]), ..Default::default() };
    batch.restored_graph(now - 59, Some(now - 59));
    batch.stamps.push((cache_dir.clone(), meta));
    let mut reports = [rep];
    batch.finish(&root, &mut reports).unwrap();
    assert!(CacheOriginMeta::load(&cache_dir).unwrap().is_some(), "restore must save stamps");
    assert_eq!(std::fs::metadata(&ext_sub).unwrap().modified().unwrap(), expected);

    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&outside);
}

#[cfg(unix)]
#[test]
fn phase2_b011_b016_b061_live_dirty_scoped_floor_and_empty_cache_reject() {
    let home = tmp_ws("p2-store");
    let repo = Repo::init(&home, "demo").unwrap();
    let main_dir = PathBuf::from(repo.get_line("main").unwrap().unwrap().path);
    std::fs::create_dir_all(main_dir.join("crate_a/src")).unwrap();
    std::fs::create_dir_all(main_dir.join("crate_b/src")).unwrap();
    std::fs::write(main_dir.join("crate_a/src/lib.rs"), "pub fn a() {}\n").unwrap();
    std::fs::write(main_dir.join("crate_b/src/lib.rs"), "pub fn b() {}\n").unwrap();
    std::fs::write(main_dir.join("layr.toml"), "[caches.sdk]\npath = \".sdk\"\nadapter = \"none\"\n").unwrap();
    let c1 = repo.commit("main", layr_core::CommitOptions { message: "c1".into(), ..Default::default() }).unwrap()[0].oid.clone();

    std::fs::write(main_dir.join("crate_b/src/lib.rs"), "pub fn b() -> u8 { 2 }\n").unwrap();
    std::os::unix::fs::symlink("../../crate_a/src/lib.rs", main_dir.join("crate_b/src/sym.rs")).unwrap();
    let c2 = repo.commit("main", layr_core::CommitOptions { message: "c2".into(), ..Default::default() }).unwrap()[0].oid.clone();

    let now = layr_core::now_unix();
    let t_old = UNIX_EPOCH + Duration::from_secs((now - 120) as u64);
    let t_edit = UNIX_EPOCH + Duration::from_secs((now - 60) as u64);
    let t_owed = UNIX_EPOCH + Duration::from_secs((now - 10) as u64);
    let t_new = UNIX_EPOCH + Duration::from_secs((now - 5) as u64);
    let set_t = |p: &Path, t: SystemTime| std::fs::File::open(p).unwrap().set_modified(t).unwrap();

    // B061: empty Evidence::None cache directory must be skipped as Unverified with 0 DB rows,
    // and `can_publish_clean_image` must reject it too.
    let sdk_dir = main_dir.join(".sdk");
    std::fs::create_dir_all(&sdk_dir).unwrap();
    let decl = CacheDecl { path: ".sdk".into(), adapter: "none".into(), history: None, limit_gb: None };
    let plat = PlatformKey::for_workspace("none", &main_dir);
    let outcome =
        CacheManager::save_declared(&repo, &main_dir, &sdk_dir, true, &c2, "sdk", &decl, &plat, &mut InstallChecks::default())
            .unwrap();
    match outcome {
        SaveOutcome::Skipped(sk) => {
            assert_eq!(sk.reason, SkipReason::Unverified);
            assert!(sk.detail.as_deref().is_some_and(|d| d.contains("empty")), "{sk:?}");
        }
        SaveOutcome::Published(e) => panic!("empty Evidence::None cache must not publish: {e:?}"),
    }
    assert!(!CacheManager::has_any_cache_rows(&repo, "sdk", ".sdk").unwrap());
    assert!(
        !CacheManager::can_publish_clean_image(
            &repo,
            &main_dir,
            &sdk_dir,
            true,
            &c2,
            "sdk",
            &decl,
            &plat,
            &mut InstallChecks::default()
        )
        .unwrap(),
        "empty Evidence::None cache must fail can_publish_clean_image"
    );

    // B016: ancestor diff (`c1` -> `c2`, changing `crate_b/src/lib.rs` and adding `crate_b/src/sym.rs`)
    // scoped to a `crate_a`-only `InputFloor`:
    //   - must NOT bump unrelated `crate_b/src/lib.rs`
    //   - MUST STILL bump changed symlink `crate_b/src/sym.rs` (Blocker #2)
    //   - must NOT backdate a newer `crate_b/src/lib.rs` during `finish()` (Blocker #3, Neutral state)
    //   - a global floor MUST fail closed and bump `crate_b/src/lib.rs`.
    set_t(&main_dir.join("crate_a/src/lib.rs"), t_old);
    set_t(&main_dir.join("crate_b/src/lib.rs"), t_new);
    set_link_mtime(&main_dir.join("crate_b/src/sym.rs"), t_old).unwrap();
    let scoped_floor = InputFloor {
        files: BTreeMap::from([("crate_a/src/lib.rs".into(), (now - 30, 0))]),
        subtrees: BTreeMap::new(),
        global: None,
        min_output: (now - 30, 0),
    };
    let mut batch_scoped = RestoreBatch { head: Some(c2.clone()), ..Default::default() };
    let (_, scoped_links) =
        batch_scoped.prepare(History::Layr(&repo), &main_dir, Some(&c1), Some(now - 30), None, Some(&scoped_floor)).unwrap();
    batch_scoped.restored_graph(now - 30, Some(now - 30));
    batch_scoped.finish(&main_dir, &mut []).unwrap();
    assert_eq!(
        std::fs::metadata(main_dir.join("crate_b/src/lib.rs")).unwrap().modified().unwrap(),
        t_new,
        "scoped ancestor floor must neither bump nor backdate unrelated changed crate_b source"
    );
    assert_eq!(scoped_links, vec!["crate_b/src/sym.rs"], "scoped ancestor floor must retain changed workspace symlinks");
    assert!(
        std::fs::metadata(main_dir.join("crate_a/src/lib.rs")).unwrap().modified().unwrap() > t_old,
        "changed workspace symlink must bump its resolved in-workspace target"
    );
    set_t(&main_dir.join("crate_b/src/lib.rs"), t_old);
    let global_floor = InputFloor { global: Some((now - 30, 0)), ..scoped_floor.clone() };
    let mut batch_global = RestoreBatch { head: Some(c2.clone()), ..Default::default() };
    batch_global.prepare(History::Layr(&repo), &main_dir, Some(&c1), Some(now - 30), None, Some(&global_floor)).unwrap();
    assert!(
        std::fs::metadata(main_dir.join("crate_b/src/lib.rs")).unwrap().modified().unwrap() > t_old,
        "global ancestor floor must fail closed and bump changed crate_b source"
    );

    // B011: live fork (`eff == None`, `floor == Some(_)`) keeps pre-build committed dirty edits at
    // donor mtime, replays post-build `owed` dirty edits, and MUST fail closed (bump & keep
    // uncertain) for newly added uncommitted files and uncommitted symlinks (Blocker #1).
    let added_rel = "crate_a/src/new_uncommitted.rs";
    let added_path = main_dir.join(added_rel);
    std::fs::write(&added_path, "pub fn added() {}\n").unwrap();
    let sym_dirty_rel = "crate_a/src/dirty_sym.rs";
    let sym_dirty_path = main_dir.join(sym_dirty_rel);
    std::os::unix::fs::symlink("new_uncommitted.rs", &sym_dirty_path).unwrap();
    set_t(&main_dir.join("crate_a/src/lib.rs"), t_edit);
    set_t(&main_dir.join("crate_b/src/lib.rs"), t_edit);
    set_t(&added_path, t_edit);
    set_link_mtime(&sym_dirty_path, t_edit).unwrap();
    let owed = BTreeMap::from([("crate_b/src/lib.rs".into(), (now - 10, 0))]);
    let mut batch_live = RestoreBatch {
        head: Some(c2.clone()),
        dirty: vec!["crate_a/src/lib.rs".into(), "crate_b/src/lib.rs".into(), added_rel.into(), sym_dirty_rel.into()],
        ..Default::default()
    };
    let (live_unbump, _) =
        batch_live.prepare(History::Layr(&repo), &main_dir, Some(&c2), None, Some(&owed), Some(&scoped_floor)).unwrap();
    assert_eq!(
        std::fs::metadata(main_dir.join("crate_a/src/lib.rs")).unwrap().modified().unwrap(),
        t_edit,
        "clean already-built committed dirty edit must keep donor mtime on live fork"
    );
    assert!(batch_live.fixed.contains("crate_a/src/lib.rs"), "dirty edit must stay fixed (never lowered)");
    assert!(!batch_live.bumped.contains_key("crate_a/src/lib.rs"), "verified committed dirty edit must not be bumped");
    assert!(batch_live.bumped.contains_key(added_rel), "newly added uncommitted file must be marked bumped/uncertain");
    assert!(
        live_unbump.contains(&sym_dirty_rel.to_string()),
        "uncommitted symlink pointing at non-committed file must fail closed as unbumpable: {live_unbump:?}"
    );
    assert!(
        std::fs::metadata(&added_path).unwrap().modified().unwrap() > t_edit,
        "newly added uncommitted file must be bumped fail-closed on live fork"
    );
    assert_eq!(
        std::fs::metadata(main_dir.join("crate_b/src/lib.rs")).unwrap().modified().unwrap(),
        t_owed,
        "post-build owed dirty edit must replay obligation mtime"
    );
    let mut batch_unfloored = RestoreBatch { head: Some(c2), dirty: vec!["crate_a/src/lib.rs".into()], ..Default::default() };
    batch_unfloored.prepare(History::Layr(&repo), &main_dir, None, None, None, None).unwrap();
    assert!(
        std::fs::metadata(main_dir.join("crate_a/src/lib.rs")).unwrap().modified().unwrap() > t_edit,
        "unfloored live fork must fail closed and bump dirty files"
    );

    // Cargo `input_floor` must fail closed (`global.is_some()`) on synthetic `"local": []` fingerprints.
    let fp_dir = main_dir.join("target/debug/.fingerprint/empty-local");
    std::fs::create_dir_all(&fp_dir).unwrap();
    std::fs::write(fp_dir.join("lib-empty.json"), r#"{"rustc":1,"local":[]}"#).unwrap();
    let cargo_floor = crate::adapters::CargoAdapter.input_floor(&main_dir.join("target"), Some(&main_dir), "target").unwrap();
    assert!(
        cargo_floor.as_ref().is_some_and(|f| f.global.is_some()),
        "empty local fingerprint array must fail closed with global floor: {cargo_floor:?}"
    );

    let _ = std::fs::remove_dir_all(&home);
}

#[cfg(unix)]
#[test]
fn verify_dir_symlinks_contained_rejects_escape_and_allows_internal() {
    let root = tmp_ws("cache-sym-contained");
    let outside = tmp_ws("cache-sym-outside");
    std::fs::write(outside.join("secret"), b"x").unwrap();
    std::fs::create_dir_all(root.join("sub")).unwrap();
    std::fs::write(root.join("sub/ok.txt"), b"ok").unwrap();
    std::os::unix::fs::symlink("sub/ok.txt", root.join("good_link")).unwrap();
    crate::promote::verify_dir_symlinks_contained(&root).unwrap();

    std::os::unix::fs::symlink(outside.join("secret"), root.join("bad_link")).unwrap();
    assert!(crate::promote::verify_dir_symlinks_contained(&root).is_err(), "escaping symlink must be rejected");
    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&outside);
}

#[test]
fn adopt_live_rejects_degraded_cache_and_merges_obligations_preserving_zero() {
    let home = tmp_ws("adopt-live-guard");
    let repo = Repo::init(&home, "demo").unwrap();
    let main_line = repo.get_line("main").unwrap().unwrap();
    let main_dir = PathBuf::from(&main_line.path);
    std::fs::write(main_dir.join("a.c"), "int a = 1;\n").unwrap();
    let head =
        repo.commit("main", layr_core::CommitOptions { message: "init".into(), ..Default::default() }).unwrap()[0].oid.clone();
    let feat_line = repo.line_new("feat", Some(&head), None).unwrap();
    let feat_dir = PathBuf::from(&feat_line.path);
    let decl = CacheDecl { path: "out".into(), adapter: "ninja".into(), history: None, limit_gb: None };
    let plat = PlatformKey::for_workspace("ninja", &main_dir);

    // 1. Degraded pre-v3 cache (missing obligations) must not be adopted.
    let old_dir = main_dir.join("out");
    std::fs::create_dir_all(&old_dir).unwrap();
    std::fs::write(old_dir.join("build.ninja"), "rule c\n  command = true\nbuild r: c ../a.c\n").unwrap();
    std::fs::write(old_dir.join("r"), b"ok").unwrap();
    let degraded = CacheOriginMeta {
        version: 2,
        adapter: "ninja".into(),
        graph_path: Some("out".into()),
        source_commit: Some(head.clone()),
        platform: Some(plat.clone()),
        obligations: None,
        ..Default::default()
    };
    degraded.save(&old_dir).unwrap();
    let copy_old = home.join("copy-old");
    std::fs::create_dir_all(&copy_old).unwrap();
    for f in ["build.ninja", "r", ".layr-cache-meta.json"] {
        std::fs::copy(old_dir.join(f), copy_old.join(f)).unwrap();
    }
    let mut batch = RestoreBatch::for_workspace(&feat_line);
    let rep_old = CacheManager::adopt_live(&repo, "feat", "out", &decl, &copy_old, &main_dir, &feat_dir, &mut batch).unwrap();
    assert!(!rep_old.warm_hit, "degraded cache must not attach as warm hit: {rep_old:?}");
    assert!(
        rep_old.diagnostic.as_deref().is_some_and(|d| d.contains("degraded")),
        "expected degraded diagnostic, got: {:?}",
        rep_old.diagnostic
    );

    // 2. Merging obligations preserves `(0, 0)` unknown-time entries instead of overwriting with a later stamp.
    let mut meta = CacheOriginMeta::verified(&head, "ninja", &plat, Path::new("out"));
    meta.platform = None;
    meta.obligations.as_mut().unwrap().insert("a.c".into(), (0, 0));
    meta.save(&old_dir).unwrap();
    // Touch a.c newer than outputs so capture_obligations also returns a non-zero stamp for a.c.
    let now = layr_core::now_unix() as u64;
    let out_t = UNIX_EPOCH + Duration::from_secs(now.saturating_sub(100));
    let src_t = UNIX_EPOCH + Duration::from_secs(now.saturating_sub(10));
    for f in ["build.ninja", "r"] {
        set_mtime(&old_dir, f, out_t);
    }
    set_mtime(&main_dir, "a.c", src_t);
    let copy_ok = home.join("copy-ok");
    std::fs::create_dir_all(&copy_ok).unwrap();
    for f in ["build.ninja", "r", ".layr-cache-meta.json"] {
        std::fs::copy(old_dir.join(f), copy_ok.join(f)).unwrap();
        if f != ".layr-cache-meta.json" {
            set_mtime(&copy_ok, f, out_t);
        }
    }
    let mut batch2 = RestoreBatch::for_workspace(&feat_line);
    let rep = CacheManager::adopt_live(&repo, "feat", "out", &decl, &copy_ok, &main_dir, &feat_dir, &mut batch2).unwrap();
    assert!(rep.preserved, "expected live adoption to preserve cache: {rep:?}");
    let merged = CacheOriginMeta::load(&copy_ok).unwrap().unwrap().obligations.unwrap();
    assert_eq!(merged.get("a.c"), Some(&(0, 0)), "(0, 0) must remain unknown-time after merge");
    let _ = std::fs::remove_dir_all(&home);
}
