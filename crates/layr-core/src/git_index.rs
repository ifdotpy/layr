//! A direct reader for the submodule gitlinks in a Git index.
//!
//! Status needs the staged gitlinks on every run. Spawning `git ls-files` costs a process
//! and a full index decode by Git. This reader handles index versions 2 to 4 and the split
//! index (`core.splitIndex`), which every line uses. It returns `None` for a format it does
//! not read (a sparse index, an unknown required extension, or an ambiguous split-index
//! merge): the caller then asks Git. A damaged file is an error, never an empty answer.

use anyhow::{bail, ensure, Context, Result};
use std::collections::BTreeMap;
use std::path::Path;

const GITLINK: u32 = 0o160000;

struct Entry { name: Vec<u8>, mode: u32, oid: [u8; 20], stage: u8 }

struct Index { entries: Vec<Entry>, link: Option<Link> }

/// The split-index link: the shared index OID and the raw delete and replace EWAH bitmaps,
/// decoded once the shared index's entry count bounds them.
struct Link { shared: [u8; 20], delete: Vec<u8>, replace: Vec<u8> }

fn be32(b: &[u8], at: usize) -> Result<u32> {
    Ok(u32::from_be_bytes(b.get(at..at + 4).context("truncated Git index")?.try_into()?))
}

/// The byte length of the serialized EWAH bitmap at the start of `b`.
fn ewah_len(b: &[u8]) -> Result<usize> {
    let words = be32(b, 4)? as usize;
    let len = words.checked_mul(8).and_then(|n| n.checked_add(12)).context("corrupt EWAH bitmap")?;
    ensure!(b.len() >= len, "truncated EWAH bitmap");
    Ok(len)
}

/// The set bit positions of the serialized EWAH bitmap `b`, each below `limit`.
fn ewah_bits(b: &[u8], limit: usize) -> Result<Vec<usize>> {
    let len = ewah_len(b)?;
    let bit_size = be32(b, 0)? as usize;
    ensure!(bit_size <= limit, "EWAH bitmap of {bit_size} bits for {limit} entries");
    let body = &b[8..len - 4];
    let words = body.len() / 8;
    let word = |i: usize| u64::from_be_bytes(body[i * 8..i * 8 + 8].try_into().expect("8 bytes"));
    let (mut bits, mut pos, mut at) = (Vec::new(), 0usize, 0usize);
    while at < words {
        let rlw = word(at);
        let run = (((rlw >> 1) & 0xffff_ffff) as usize).checked_mul(64).context("corrupt EWAH bitmap")?;
        let literals = (rlw >> 33) as usize;
        let end = pos.checked_add(run).context("corrupt EWAH bitmap")?;
        if rlw & 1 == 1 { bits.extend(pos.min(bit_size)..end.min(bit_size)); }
        pos = end;
        ensure!(literals < words - at, "corrupt EWAH bitmap");
        for k in 0..literals {
            let w = word(at + 1 + k);
            let next = pos.checked_add(64).context("corrupt EWAH bitmap")?;
            bits.extend((0..64).filter(|b| (w >> b) & 1 == 1).map(|b| pos + b).filter(|&b| b < bit_size));
            pos = next;
        }
        at += 1 + literals;
    }
    Ok(bits)
}

fn parse(buf: &[u8]) -> Result<Option<Index>> {
    ensure!(buf.len() >= 32 && &buf[..4] == b"DIRC", "not a Git index");
    let (body, sum) = buf.split_at(buf.len() - 20);
    // `index.skipHash` writes a zero trailer.
    if sum.iter().any(|&b| b != 0) {
        ensure!(layr_objects::git_codec::sha1_digest(body) == sum, "Git index checksum mismatch");
    }
    let version = be32(buf, 4)?;
    if !(2..=4).contains(&version) { return Ok(None); }
    let count = be32(buf, 8)? as usize;
    let (mut pos, mut entries, mut prev) = (12usize, Vec::with_capacity(count.min(1 << 20)), Vec::<u8>::new());
    for _ in 0..count {
        let start = pos;
        let fixed = body.get(start..start + 62).context("truncated Git index entry")?;
        let mode = be32(fixed, 24)?;
        // A sparse directory can hide gitlinks even without an sdir extension.
        if mode & 0o170000 == 0o040000 { return Ok(None); }
        let oid: [u8; 20] = fixed[40..60].try_into()?;
        let flags = u16::from_be_bytes([fixed[60], fixed[61]]);
        let mut p = start + 62;
        if version >= 3 && flags & 0x4000 != 0 { p += 2; }
        let name = if version == 4 {
            let mut strip = 0usize;
            loop {
                let c = *body.get(p).context("truncated Git index entry")?;
                p += 1;
                // A prefix longer than the previous path is corrupt; stop before it can overflow.
                ensure!(strip <= prev.len(), "corrupt Git index path prefix");
                strip = (strip << 7) | (c & 0x7f) as usize;
                if c & 0x80 == 0 { break; }
                strip += 1;
            }
            let end = p + memchr::memchr(0, body.get(p..).context("truncated Git index entry")?).context("unterminated Git index path")?;
            ensure!(strip <= prev.len(), "corrupt Git index path prefix");
            let mut name = prev[..prev.len() - strip].to_vec();
            name.extend_from_slice(&body[p..end]);
            pos = end + 1;
            name
        } else {
            let len = match (flags & 0x0fff) as usize {
                0x0fff => memchr::memchr(0, body.get(p..).context("truncated Git index entry")?).context("unterminated Git index path")?,
                n => n,
            };
            let name = body.get(p..p + len).context("truncated Git index path")?.to_vec();
            pos = start + ((p - start + len + 8) & !7);
            name
        };
        prev.clone_from(&name);
        entries.push(Entry { name, mode, oid, stage: ((flags >> 12) & 3) as u8 });
    }
    let mut link = None;
    while pos + 8 <= body.len() {
        let sig = &body[pos..pos + 4];
        let size = be32(body, pos + 4)? as usize;
        let end = (pos + 8).checked_add(size).context("corrupt Git index extension size")?;
        let data = body.get(pos + 8..end).context("truncated Git index extension")?;
        match sig {
            b"link" => {
                let shared: [u8; 20] = data.get(..20).context("truncated link extension")?.try_into()?;
                let (delete, replace) = if data.len() > 20 {
                    let used = ewah_len(&data[20..])?;
                    let rest = data.get(20 + used..).context("truncated link extension")?;
                    ensure!(ewah_len(rest)? == rest.len(), "trailing bytes in link extension");
                    (data[20..20 + used].to_vec(), rest.to_vec())
                } else { Default::default() };
                link = Some(Link { shared, delete, replace });
            }
            // Optional extensions start with an upper-case letter. A sparse index (`sdir`) or
            // any other required one changes what the entries mean.
            s if s[0].is_ascii_uppercase() => {}
            _ => return Ok(None),
        }
        pos = end;
    }
    ensure!(pos == body.len(), "trailing bytes in Git index");
    Ok(Some(Index { entries, link }))
}

/// Merge a split index into its shared base, as Git's `merge_base_index` does.
fn merge(base: Index, split: Index, link: Link) -> Result<Option<Vec<Entry>>> {
    let limit = base.entries.len();
    let (delete, replace) = if link.delete.is_empty() { Default::default() } else { (ewah_bits(&link.delete, limit)?, ewah_bits(&link.replace, limit)?) };
    Ok(merge_entries(base, split, &delete, &replace))
}

fn merge_entries(base: Index, split: Index, delete: &[usize], replace: &[usize]) -> Option<Vec<Entry>> {
    let mut slots: Vec<Option<Entry>> = base.entries.into_iter().map(Some).collect();
    let mut overlay = split.entries.into_iter();
    for &i in delete { *slots.get_mut(i)? = None; }
    for &i in replace {
        let slot = slots.get_mut(i)?;
        let base = slot.take()?; // replaced and deleted is a corrupt link
        let mut e = overlay.next()?;
        if !e.name.is_empty() { return None; }
        e.name = base.name;
        *slot = Some(e);
    }
    let mut out: BTreeMap<(Vec<u8>, u8), Entry> = slots.into_iter().flatten().map(|e| ((e.name.clone(), e.stage), e)).collect();
    for e in overlay {
        // An added entry with no name belongs to a replace bitmap that ran out: corrupt.
        if e.name.is_empty() { return None; }
        // Added entries normally carry new names. Stage or file/directory replacement rules
        // are Git's to apply.
        let mut below = e.name.clone();
        below.push(b'/');
        let has = |name: &[u8]| out.range((name.to_vec(), 0)..=(name.to_vec(), 3)).next().is_some();
        let clash = has(&e.name)
            || out.range((below.clone(), 0)..).next().is_some_and(|((n, _), _)| n.starts_with(&below))
            || e.name.iter().enumerate().any(|(i, &c)| c == b'/' && has(&e.name[..i]));
        if clash { return None; }
        out.insert((e.name.clone(), e.stage), e);
    }
    Some(out.into_values().collect())
}

/// The gitlinks (path, OID, stage) staged in `dot_git/index`, or `None` when Git must read it.
pub(crate) fn read_gitlinks(dot_git: &Path) -> Result<Option<Vec<(String, layr_objects::GitOid, u8)>>> {
    let buf = std::fs::read(dot_git.join("index")).with_context(|| format!("cannot read {}/index", dot_git.display()))?;
    let Some(mut index) = parse(&buf)? else { return Ok(None) };
    let entries = match index.link.take() {
        None => index.entries,
        // An all-zero OID names no shared index: this file holds every entry.
        Some(link) if link.shared == [0u8; 20] => index.entries,
        Some(link) => {
            let shared = dot_git.join(format!("sharedindex.{}", hex::encode(link.shared)));
            let buf = match std::fs::read(&shared) {
                Ok(b) => b,
                // A concurrent Git may have replaced the shared index since `index` was read.
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(e) => return Err(e).with_context(|| format!("cannot read {}", shared.display())),
            };
            let Some(base) = parse(&buf)? else { return Ok(None) };
            if base.link.is_some() { bail!("shared Git index {} has its own link extension", shared.display()); }
            let Some(merged) = merge(base, index, link)? else { return Ok(None) };
            merged
        }
    };
    entries.into_iter().filter(|e| e.mode == GITLINK).map(|e| {
        let path = String::from_utf8(e.name).context("non-UTF-8 gitlink path in Git index")?;
        Ok((path, layr_objects::GitOid(e.oid), e.stage))
    }).collect::<Result<_>>().map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git").arg("-C").arg(dir).args(args)
            .env("GIT_CONFIG_NOSYSTEM", "1").env("HOME", dir).env("GIT_AUTHOR_NAME", "t").env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t").env("GIT_COMMITTER_EMAIL", "t@t").output().unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap()
    }

    fn git_gitlinks(dir: &Path) -> Vec<(String, layr_objects::GitOid, u8)> {
        git(dir, &["ls-files", "-s", "-z"]).split('\0').filter_map(|row| row.strip_prefix("160000 ")).map(|row| {
            let (meta, path) = row.split_once('\t').unwrap();
            let (oid, stage) = meta.split_once(' ').unwrap();
            (path.to_owned(), layr_objects::GitOid::from_hex(oid).unwrap(), stage.parse().unwrap())
        }).collect()
    }

    struct Scratch(std::path::PathBuf);
    impl Scratch {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("layr-git-index-{}", uuid::Uuid::now_v7().simple()));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
        fn path(&self) -> &Path { &self.0 }
    }
    impl Drop for Scratch { fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); } }

    fn link(dir: &Path, path: &str, n: u8) {
        let oid = format!("{n:02x}").repeat(20);
        git(dir, &["update-index", "--add", "--cacheinfo", &format!("160000,{oid},{path}")]);
    }

    #[cfg(unix)]
    #[test]
    fn shared_gitfile_and_volume_symlink_keep_separate_indexes_and_monitors() -> Result<()> {
        use crate::{git, Repo, CommitOptions, resolve_line_git_dir};
        use std::fs;
        let tmp = Scratch::new();
        let repo = Repo::init(tmp.path(), "app")?;
        let main = repo.project_dir.join("lines/main");
        fs::write(main.join("seed"), "base")?;
        repo.commit("main", CommitOptions { message: "base".into(), ..Default::default() })?;
        let native = repo.get_line("main")?.unwrap();
        let root = tmp.path().join("volume");
        fs::create_dir(&root)?;
        fs::copy(main.join("seed"), root.join("seed"))?;
        let mut live = native.clone();
        live.name = "live".into();
        live.attached_ref = Some("refs/heads/live".into());
        live.storage_id = Some(Repo::new_line_storage_id());
        live.mount_kind = "fuse".into();
        live.path = root.display().to_string();
        live.is_attached = true;
        let dir = repo.prepare_fuse_git(&live)?;
        let hook = r"printf 'layr:7:1\0' #";
        git::configure_live_monitor(&dir, hook)?;
        std::os::unix::fs::symlink(&dir, root.join(".git"))?;
        repo.register_fuse_line(&live)?;
        assert_eq!(git::mark_index_fsmonitor_valid(&root, &dir, hook, || Ok(vec![]))?, None);
        assert_eq!(git(&root, &["ls-files", "-f"]), "h seed\n");
        assert_eq!(git(&root, &["config", "--worktree", "core.fsmonitor"]).trim(), hook);
        assert_eq!(git(&main, &["config", "core.fsmonitor"]).trim(), "false");
        assert!(!fs::read_to_string(repo.common_git().join("config"))?.contains("fsmonitor"));
        for (line, id) in [(&native, 1), (&live, 2)] {
            let path = Path::new(&line.path);
            let dg = resolve_line_git_dir(path)?;
            assert_eq!(dg, repo.line_git_dir(line).canonicalize()?);
            assert_eq!(fs::read_to_string(dg.join("layr-index-synced"))?.trim(), line.layer_heads["main"]);
            link(path, "sub", id);
            git(path, &["update-index", "--split-index"]);
            assert_eq!(read_gitlinks(&dg)?, Some(git_gitlinks(path)));
            let staged = repo.read_synced_staged_gitlinks(line, Some(&line.layer_heads["main"]))?.unwrap();
            assert_eq!(staged["sub"].0, [id; 20]);
        }
        Ok(())
    }

    /// Every index version and the split index give exactly what `git ls-files` gives,
    /// across additions, replacements and deletions on top of a shared index.
    #[test]
    fn gitlinks_match_git_for_every_index_format() {
        for (version, split) in [("2", false), ("3", false), ("4", false), ("2", true), ("4", true)] {
            let tmp = Scratch::new();
            let dir = tmp.path();
            git(dir, &["init", "-q"]);
            git(dir, &["config", "core.splitIndex", if split { "true" } else { "false" }]);
            git(dir, &["config", "splitIndex.maxPercentChange", "100"]);
            for i in 0..40 { std::fs::write(dir.join(format!("f{i:02}-{}", "x".repeat(i * 3))), format!("{i}")).unwrap(); }
            git(dir, &["add", "."]);
            for i in 0..6 { link(dir, &format!("deps/mod{i}"), i + 1); }
            git(dir, &["update-index", "--index-version", version]);
            if split { git(dir, &["update-index", "--split-index"]); }
            git(dir, &["commit", "-qm", "base"]);
            // Changes after the shared index was written land in the split part.
            link(dir, "deps/mod1", 0x41);
            link(dir, "deps/new", 0x42);
            git(dir, &["update-index", "--force-remove", "deps/mod3"]);
            git(dir, &["update-index", "--force-remove", "f05-xxxxxxxxxxxxxxx"]);
            git(dir, &["update-index", "--assume-unchanged", "f07-xxxxxxxxxxxxxxxxxxxxx"]);
            let ours = read_gitlinks(&dir.join(".git")).unwrap().expect("format is supported");
            assert_eq!(ours, git_gitlinks(dir), "index version {version}, split {split}");
            if split {
                let idx = std::fs::read(dir.join(".git/index")).unwrap();
                assert!(parse(&idx).unwrap().unwrap().link.is_some(), "the test must exercise a split index");
            }
        }
    }

    #[test]
    fn a_missing_shared_index_hands_the_read_to_git() {
        let tmp = Scratch::new();
        let dir = tmp.path();
        git(dir, &["init", "-q"]);
        git(dir, &["config", "core.splitIndex", "true"]);
        link(dir, "deps/a", 1);
        git(dir, &["update-index", "--split-index"]);
        for e in std::fs::read_dir(dir.join(".git")).unwrap().flatten() {
            if e.file_name().to_string_lossy().starts_with("sharedindex.") { std::fs::remove_file(e.path()).unwrap(); }
        }
        assert!(read_gitlinks(&dir.join(".git")).unwrap().is_none());
    }

    fn ewah(bit_size: u32, words: &[u64]) -> Vec<u8> {
        let mut b = bit_size.to_be_bytes().to_vec();
        b.extend((words.len() as u32).to_be_bytes());
        for w in words { b.extend(w.to_be_bytes()); }
        b.extend(0u32.to_be_bytes());
        b
    }

    #[test]
    fn ewah_bitmaps_are_bounded() {
        // One run word of 64 set bits, cut to the bitmap's 10-bit size.
        assert_eq!(ewah_bits(&ewah(10, &[1 | (1 << 1)]), 10).unwrap(), (0..10).collect::<Vec<_>>());
        // A literal word after an empty run.
        assert_eq!(ewah_bits(&ewah(70, &[1 << 33, 0b101]), 70).unwrap(), vec![0, 2]);
        // More bits than the shared index has entries.
        assert!(ewah_bits(&ewah(11, &[0]), 10).is_err());
        // A word count past the end, a literal count past the end, and a huge word count.
        assert!(ewah_len(&ewah(1, &[0])[..15]).is_err());
        assert!(ewah_bits(&ewah(64, &[5 << 33]), 64).is_err());
        let mut huge = ewah(1, &[]);
        huge[4..8].copy_from_slice(&u32::MAX.to_be_bytes());
        assert!(ewah_len(&huge).is_err());
    }

    fn entry(name: &str) -> Entry { Entry { name: name.as_bytes().to_vec(), mode: GITLINK, oid: [0; 20], stage: 0 } }

    #[test]
    fn a_split_entry_that_clashes_with_a_path_hands_the_read_to_git() {
        let index = |names: &[&str]| Index { entries: names.iter().map(|n| entry(n)).collect(), link: None };
        for (base, added) in [(&["a"][..], "a/b"), (&["a/b"][..], "a"), (&["a"][..], "a"), (&["x/y/z"][..], "x/y")] {
            assert!(merge_entries(index(base), index(&[added]), &[], &[]).is_none(), "{base:?} + {added}");
        }
        let merged = merge_entries(index(&["a", "ab/c"]), index(&["a.b", "b"]), &[], &[]).unwrap();
        assert_eq!(merged.iter().map(|e| String::from_utf8_lossy(&e.name).into_owned()).collect::<Vec<_>>(), ["a", "a.b", "ab/c", "b"]);
    }

    /// A v4 index with one entry whose path prefix is `varint`, and a zero (skipHash) trailer.
    fn v4_index(varint: &[u8]) -> Vec<u8> {
        let mut b = b"DIRC".to_vec();
        b.extend(4u32.to_be_bytes());
        b.extend(1u32.to_be_bytes());
        let mut fixed = [0u8; 62];
        fixed[24..28].copy_from_slice(&GITLINK.to_be_bytes());
        fixed[60..62].copy_from_slice(&1u16.to_be_bytes());
        b.extend(fixed);
        b.extend(varint);
        b.extend(b"a\0");
        b.extend([0u8; 20]);
        b
    }

    #[test]
    fn malformed_v4_path_prefixes_are_errors() {
        assert!(parse(&v4_index(&[0])).unwrap().is_some());
        // A prefix longer than the previous path, and one that would overflow.
        assert!(parse(&v4_index(&[1])).is_err());
        assert!(parse(&v4_index(&[0xff; 12])).is_err());
    }

    #[test]
    fn an_added_split_entry_without_a_name_hands_the_read_to_git() {
        let index = |names: &[&str]| Index { entries: names.iter().map(|n| entry(n)).collect(), link: None };
        assert!(merge_entries(index(&["a"]), index(&[""]), &[], &[]).is_none());
    }

    #[test]
    fn a_damaged_index_is_an_error() {
        let tmp = Scratch::new();
        git(tmp.path(), &["init", "-q"]);
        std::fs::write(tmp.path().join("a"), "a").unwrap();
        git(tmp.path(), &["add", "a"]);
        let path = tmp.path().join(".git/index");
        let mut bytes = std::fs::read(&path).unwrap();
        bytes[20] ^= 1;
        std::fs::write(&path, bytes).unwrap();
        assert!(read_gitlinks(&tmp.path().join(".git")).is_err());
    }
}
