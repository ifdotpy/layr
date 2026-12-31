//! Flattened copies of large Git trees, keyed by tree OID. A tree never changes, so a valid file
//! is always current. Status and snap read the head tree on every run: one file read replaces
//! one object read per directory.

use crate::repo_merge::GitTreeLeaf;
use anyhow::{Context, Result};
use layr_objects::GitOid;
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

/// The flattened entries of `tree`, from the cache or from `read`, which then fills the cache.
pub(crate) fn cached(
    project_dir: &Path,
    tree: &GitOid,
    read: impl FnOnce() -> Result<BTreeMap<String, GitTreeLeaf>>,
) -> Result<BTreeMap<String, GitTreeLeaf>> {
    let path = project_dir.join(DIR).join(tree.to_string());
    if let Some(hit) = fs::read(&path).ok().and_then(|b| decode(tree, &b)) {
        return Ok(hit);
    }
    let out = read()?;
    // The cache is derived from an immutable tree: a failed write only costs the next read.
    if out.len() >= MIN_ENTRIES {
        let _ = store(&path, tree, &out);
    }
    Ok(out)
}

const DIR: &str = "flat-trees";
const MIN_ENTRIES: usize = 512;
const KEEP: usize = 64;
const MAGIC: &[u8; 8] = b"LAYRFT01";

fn decode(tree: &GitOid, bytes: &[u8]) -> Option<BTreeMap<String, GitTreeLeaf>> {
    let oid_len = tree.byte_len();
    let head_len = 8 + oid_len;
    let body_len = bytes.len().checked_sub(head_len + 32)?;
    let (head, rest) = bytes.split_at(head_len);
    let (body, sum) = rest.split_at(body_len);
    if &head[..8] != MAGIC || &head[8..] != tree.as_bytes() || blake3::hash(body).as_bytes() != sum {
        return None;
    }
    let mut out = BTreeMap::new();
    let mut cur = body;
    while !cur.is_empty() {
        let len = u32::from_le_bytes(cur.get(..4)?.try_into().ok()?) as usize;
        let (path_end, mode_end) = (len.checked_add(4)?, len.checked_add(8)?);
        let end = mode_end.checked_add(oid_len)?;
        let path = std::str::from_utf8(cur.get(4..path_end)?).ok()?.to_owned();
        let mode = u32::from_le_bytes(cur.get(path_end..mode_end)?.try_into().ok()?);
        let oid = GitOid::from_slice(cur.get(mode_end..end)?).ok()?;
        out.insert(path, GitTreeLeaf::from_git_mode(mode, oid));
        cur = &cur[end..];
    }
    Some(out)
}

fn store(path: &Path, tree: &GitOid, entries: &BTreeMap<String, GitTreeLeaf>) -> Result<()> {
    let mut body = Vec::with_capacity(entries.len() * 64);
    for (p, leaf) in entries {
        body.extend_from_slice(&u32::try_from(p.len())?.to_le_bytes());
        body.extend_from_slice(p.as_bytes());
        body.extend_from_slice(&leaf.mode.to_le_bytes());
        body.extend_from_slice(leaf.oid.as_bytes());
    }
    let mut file = Vec::with_capacity(body.len() + 8 + tree.byte_len() + 32);
    file.extend_from_slice(MAGIC);
    file.extend_from_slice(tree.as_bytes());
    file.extend_from_slice(&body);
    file.extend_from_slice(blake3::hash(&body).as_bytes());
    let dir = path.parent().context("flat tree cache path has no parent")?;
    fs::create_dir_all(dir)?;
    layr_objects::fsutil::write_file_atomic(path, &file, "flat-tree", None, false)?;
    // Keep the newest files: old heads are rarely read again.
    let mut files: Vec<_> =
        fs::read_dir(dir)?.filter_map(|e| e.ok()).filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path()))).collect();
    if files.len() > KEEP {
        files.sort();
        for (_, old) in &files[..files.len() - KEEP] {
            let _ = fs::remove_file(old);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("layr-flat-tree-{}", uuid::Uuid::now_v7().simple()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn tree(n: usize) -> BTreeMap<String, GitTreeLeaf> {
        (0..n)
            .map(|i| {
                (
                    format!("dir{}/file-{i}", i % 7),
                    GitTreeLeaf::from_git_mode(if i % 5 == 0 { 0o100755 } else { 0o100644 }, GitOid::Sha1([i as u8; 20])),
                )
            })
            .collect()
    }

    fn read_count(dir: &Path, oid: &GitOid, want: &BTreeMap<String, GitTreeLeaf>) -> usize {
        let mut reads = 0;
        let got = cached(dir, oid, || {
            reads += 1;
            Ok(want.clone())
        })
        .unwrap();
        assert_eq!(&got, want);
        reads
    }

    #[test]
    fn a_large_tree_is_read_once_and_then_served_from_its_copy() {
        let dir = scratch();
        let (oid, want) = (GitOid::Sha1([1; 20]), tree(MIN_ENTRIES));
        assert_eq!(read_count(&dir, &oid, &want), 1);
        assert_eq!(read_count(&dir, &oid, &want), 0);
        // A small tree is cheap to read: no copy.
        let (small, few) = (GitOid::Sha1([2; 20]), tree(MIN_ENTRIES - 1));
        assert_eq!(read_count(&dir, &small, &few), 1);
        assert!(!dir.join(DIR).join(small.to_string()).exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_damaged_or_foreign_copy_is_never_served() {
        let dir = scratch();
        let (oid, want) = (GitOid::Sha1([3; 20]), tree(MIN_ENTRIES));
        assert_eq!(read_count(&dir, &oid, &want), 1);
        let path = dir.join(DIR).join(oid.to_string());
        let good = fs::read(&path).unwrap();
        // One flipped byte in the entries, a truncated file, and another tree's copy under this name.
        let mut flipped = good.clone();
        flipped[40] ^= 1;
        let other = GitOid::Sha1([4; 20]);
        assert_eq!(read_count(&dir, &other, &tree(MIN_ENTRIES + 1)), 1);
        let foreign = fs::read(dir.join(DIR).join(other.to_string())).unwrap();
        for bad in [flipped, good[..good.len() - 1].to_vec(), good[..10].to_vec(), foreign] {
            fs::write(&path, &bad).unwrap();
            assert_eq!(read_count(&dir, &oid, &want), 1);
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_the_newest_copies_are_kept() {
        let dir = scratch();
        let want = tree(MIN_ENTRIES);
        for i in 0..KEEP + 3 {
            read_count(&dir, &GitOid::Sha1([i as u8 + 10; 20]), &want);
        }
        assert_eq!(fs::read_dir(dir.join(DIR)).unwrap().count(), KEEP);
        let _ = fs::remove_dir_all(&dir);
    }
}
