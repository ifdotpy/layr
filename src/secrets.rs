//! Exact-value checks of shared changes. The private index holds HMACs only.

use crate::ctx::Ctx;
use crate::fsutil;
use crate::repo::{Repo, Snap};
use anyhow::{bail, Context, Result};
use hmac::{Hmac, Mac};
use layr_hashers::ContentAddress;
use rand::RngCore;
use std::collections::{BTreeSet, VecDeque};
use std::fs::OpenOptions;
use std::io::{BufRead, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

type HmacSha256 = Hmac<ContentAddress>;

#[derive(Default)]
struct Index {
    hashes: BTreeSet<String>,
    max_len: usize,
}
impl Index {
    fn add(&mut self, key: &[u8], value: &str) {
        if candidate(value) {
            self.hashes.insert(digest(key, value.as_bytes()));
            self.max_len = self.max_len.max(value.len());
        }
    }
}

fn digest(key: &[u8], value: &[u8]) -> String {
    let mut mac = HmacSha256::new_from_slice(key).expect("HMAC accepts any key length");
    mac.update(value);
    hex::encode(mac.finalize().into_bytes())
}

fn candidate(value: &str) -> bool {
    value.chars().count() >= 12
        && !(value.len() < 20 && (value.bytes().all(|b| b.is_ascii_alphabetic()) || value.bytes().all(|b| b.is_ascii_digit())))
}

fn add_values(key: &[u8], data: &[u8], index: &mut Index) {
    add_source(key, data, index, true);
}

fn add_source(key: &[u8], data: &[u8], index: &mut Index, whole: bool) {
    let mut add = |v: &str| index.add(key, v);
    if whole && data.len() <= 4096 {
        if let Ok(text) = std::str::from_utf8(data) {
            add(text);
            add(text.trim_end_matches(['\r', '\n']));
        }
    }
    for line in data.split(|b| *b == b'\n') {
        let Ok(line) = std::str::from_utf8(line) else { continue };
        if let Some((name, value)) = line.split_once('=') {
            let name = name.trim().strip_prefix("export ").unwrap_or(name.trim());
            if !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
                let value = value.trim();
                let value = if value.len() >= 2
                    && ((value.starts_with('"') && value.ends_with('"')) || (value.starts_with('\'') && value.ends_with('\'')))
                {
                    &value[1..value.len() - 1]
                } else {
                    value
                };
                add(value);
            }
        }
    }
}

fn project_key(repo: &Repo) -> Result<Vec<u8>> {
    let path = repo.p.meta_dir().join("secrets.key");
    if !path.exists() {
        let mut key = [0u8; 32];
        rand::rngs::OsRng.fill_bytes(&mut key);
        let temporary = repo.p.meta_dir().join(format!(".secrets-key-{}", crate::ids::new_id()));
        let mut f =
            OpenOptions::new().write(true).create_new(true).mode(0o600).custom_flags(libc::O_NOFOLLOW).open(&temporary)?;
        f.write_all(&key)?;
        f.sync_all()?;
        let result = std::fs::hard_link(&temporary, &path);
        let _ = std::fs::remove_file(&temporary);
        match result {
            Ok(()) => std::fs::File::open(repo.p.meta_dir())?.sync_all()?,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e.into()),
        }
    }
    let mut key = Vec::new();
    OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW).open(&path)?.take(33).read_to_end(&mut key)?;
    if key.len() != 32 {
        bail!("invalid project secret index key");
    }
    Ok(key)
}

fn source_file(root: &Path, path: &str, key: &[u8], index: &mut Index) -> Result<()> {
    if !fsutil::lmeta(root, path).is_some_and(|m| m.is_file()) {
        return Ok(());
    }
    let f = crate::tree::Tree::open(root)?.open_read(path)?;
    if f.metadata()?.len() <= 4096 {
        let mut data = Vec::new();
        f.take(4097).read_to_end(&mut data)?;
        add_values(key, &data, index);
    } else {
        let mut reader = std::io::BufReader::new(f);
        let mut line = Vec::new();
        while reader.read_until(b'\n', &mut line)? != 0 {
            add_source(key, &line, index, false);
            line.clear();
        }
    }
    Ok(())
}

/// Rebuild on each check, including uncommitted source changes. No source bytes reach disk.
fn index(ctx: &Ctx, repo: &Repo, key: &[u8]) -> Result<Index> {
    let mut hashes = Index::default();
    let mut overlay_paths = BTreeSet::new();
    let mut skipped_overlays = BTreeSet::new();
    for name in repo.overlay_names()? {
        // A machine without the overlay key has no overlay project and no values to protect.
        let Ok(overlay) = repo.overlay_repo(&name) else {
            skipped_overlays.insert(name);
            continue;
        };
        if !repo.reads_overlay(&name, ctx.caller.uid, ctx.caller.gid)? {
            skipped_overlays.insert(name);
            continue;
        }
        // A folder overlay holds build output, not values: reading it would hash a whole cache
        // folder on every check (docs/cache-overlays.md).
        if repo.overlay_setting(&name, "folder")?.is_some() {
            skipped_overlays.insert(name);
            continue;
        }
        // An overlay with `secret-index=off` holds non-secret code/patches, not credentials.
        if !repo.overlay_props(&name)?.secret_index {
            skipped_overlays.insert(name);
            continue;
        }
        for line in overlay.lines()? {
            let root = overlay.state_root(&line.head)?;
            for path in crate::overlay::files_of(&root)? {
                source_file(&root, &path, key, &mut hashes)?;
                overlay_paths.insert(path);
            }
        }
    }
    let configured = repo.p.config_value("secrets.paths")?;
    let patterns: Vec<String> = match configured {
        None => Vec::new(),
        Some(serde_json::Value::String(v)) => v.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect(),
        Some(serde_json::Value::Array(v)) => v
            .into_iter()
            .map(|p| p.as_str().map(str::to_string).context("secrets.paths must contain strings"))
            .collect::<Result<_>>()?,
        Some(_) => bail!("secrets.paths must be a string or an array of patterns"),
    };
    for line in repo.lines()? {
        // A root caller may inspect all project lines; other callers use their own files.
        if line.owner != ctx.caller.uid && !ctx.caller.is_root() {
            continue;
        }
        overlay_paths.extend(
            repo.pending_moves(&line)
                .into_iter()
                .filter(|(_, overlay_name)| !skipped_overlays.contains(overlay_name))
                .map(|(path, _)| path),
        );
        let root = repo.working(&line);
        if !root.exists() {
            continue;
        }
        // Without patterns only the overlay paths count: no walk of the whole folder.
        if patterns.is_empty() {
            for path in &overlay_paths {
                let skipped = path.match_indices('/').map(|(i, _)| &path[..i]).chain([path.as_str()]).any(crate::repo::skip_path);
                if !skipped {
                    source_file(&root, path, key, &mut hashes)?;
                }
            }
            continue;
        }
        let mut matcher = ignore::gitignore::GitignoreBuilder::new(&root);
        for pattern in &patterns {
            matcher.add_line(None, pattern)?;
        }
        let matcher = matcher.build()?;
        for path in crate::overlay::files_of(&root)? {
            if overlay_paths.contains(&path) || matcher.matched_path_or_any_parents(&path, false).is_ignore() {
                source_file(&root, &path, key, &mut hashes)?;
            }
        }
    }
    fsutil::atomic_write(
        &repo.p.meta_dir().join(format!("secrets-index-{}.json", ctx.caller.uid)),
        &serde_json::to_vec(&hashes.hashes)?,
        0o600,
    )?;
    Ok(hashes)
}

fn allowed(repo: &Repo) -> Result<BTreeSet<(String, String)>> {
    Ok(repo
        .p
        .db
        .declassifications()?
        .into_iter()
        .filter_map(|r| {
            Some((r.data["declassify"]["path"].as_str()?.to_string(), r.data["declassify"]["hmac"].as_str()?.to_string()))
        })
        .collect())
}

fn matches_line(key: &[u8], index: &Index, line: &str) -> BTreeSet<String> {
    static TOKENS: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let tokens = TOKENS.get_or_init(|| regex::Regex::new(r"[A-Za-z0-9_+/=.-]{12,}").expect("constant expression"));
    let mut found = BTreeSet::new();
    for token in tokens.find_iter(line) {
        let mut value = token.as_str();
        if value.len() > index.max_len + 1 {
            value = &value[value.len() - index.max_len - 1..];
        }
        loop {
            let hash = digest(key, value.as_bytes());
            if index.hashes.contains(&hash) {
                found.insert(hash);
            }
            // KEY=value uses the same alphabet as a value, including base64 padding.
            match value.split_once('=') {
                Some((_, suffix)) if suffix.len() >= 12 => value = suffix,
                _ => break,
            }
        }
    }
    found
}

/// Maximum distinct `(path, hmac)` secret findings collected in a single scan pass.
const MAX_FINDINGS: usize = 20;

struct Finding {
    path: String,
    location: String,
    hash: String,
    rev: String,
}

#[derive(Default)]
struct Findings {
    items: Vec<Finding>,
    seen: BTreeSet<(String, String)>,
    truncated: bool,
}

impl Findings {
    fn full(&self) -> bool {
        self.truncated
    }

    fn record(&mut self, path: &str, location: String, hash: String, rev: &str) {
        let key = (path.to_string(), hash.clone());
        if self.seen.contains(&key) {
            return;
        }
        if self.items.len() >= MAX_FINDINGS {
            self.truncated = true;
            return;
        }
        self.seen.insert(key);
        self.items.push(Finding {
            path: path.to_string(),
            location,
            hash,
            rev: rev.to_string(),
        });
    }

    fn into_result(self) -> Result<()> {
        if self.items.is_empty() {
            return Ok(());
        }
        if self.items.len() == 1 && !self.truncated {
            let f = &self.items[0];
            return Err(refusal(&f.path, &f.location, &f.hash, &f.rev));
        }
        let mut lines = Vec::with_capacity(self.items.len() + 2);
        let more = if self.truncated {
            format!(" (stopped after {MAX_FINDINGS} distinct findings; more may exist)")
        } else {
            String::new()
        };
        lines.push(format!("{} secrets detected{more}:", self.items.len()));
        for f in &self.items {
            let (scope, quoted, rev) = refusal_parts(&f.path, &f.hash, &f.rev);
            lines.push(format!(
                "  {}:{}; declassify id {scope}; layr approve --declassify {quoted} {rev}",
                f.path, f.location
            ));
        }
        lines.push("keep the values in an overlay, or an admin marks each as not secret with the commands above".into());
        Err(anyhow::anyhow!(lines.join("\n")))
    }
}

fn refusal_parts(path: &str, hash: &str, rev: &str) -> (String, String, String) {
    let scope = format!("{path}@{}", &hash[..16]);
    let quoted = format!("'{}'", scope.replace('\'', "'\"'\"'"));
    let display = crate::ids::display(rev);
    let rev = if display != rev && display.len() > 7 { display[..7].to_string() } else { rev.to_string() };
    (scope, quoted, rev)
}

fn refusal(path: &str, location: &str, hash: &str, rev: &str) -> anyhow::Error {
    let (scope, quoted, rev) = refusal_parts(path, hash, rev);
    anyhow::anyhow!(
        "secret detected at {path}:{location}; declassify id {scope};\n\
         keep the value in an overlay, or an admin marks it as not secret: layr approve --declassify {quoted} {rev}"
    )
}

fn token_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"_+/=.-".contains(&b)
}

/// Keep the token suffix across chunk boundaries, bounded by the longest indexed value.
/// One extra byte prevents a suffix of a longer token from matching a whole value.
fn scan_large(
    root: &(impl fsutil::Src + ?Sized),
    path: &str,
    key: &[u8],
    index: &Index,
    approvals: &BTreeSet<(String, String)>,
    rev: &str,
    findings: &mut Findings,
) -> Result<()> {
    let mut file = OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW).open(root.at(path)?)?;
    let mut chunk = vec![0u8; 1 << 20];
    let mut token = VecDeque::new();
    let mut offset = 0u64;
    let mut start = 0u64;
    let mut length = 0u64;
    let finish = |token: &mut VecDeque<u8>, start: u64, length: u64, findings: &mut Findings| -> Result<()> {
        if length >= 12 {
            let text = std::str::from_utf8(token.make_contiguous())?;
            for hash in matches_line(key, index, text) {
                if !approvals.contains(&(path.to_string(), hash.clone())) {
                    findings.record(path, format!("byte {start}"), hash, rev);
                    if findings.full() {
                        break;
                    }
                }
            }
        }
        token.clear();
        Ok(())
    };
    loop {
        if findings.full() {
            return Ok(());
        }
        let n = file.read(&mut chunk)?;
        if n == 0 {
            break;
        }
        for &b in &chunk[..n] {
            if token_byte(b) {
                if length == 0 {
                    start = offset;
                }
                token.push_back(b);
                if token.len() > index.max_len + 1 {
                    token.pop_front();
                }
                length += 1;
            } else {
                finish(&mut token, start, length, findings)?;
                length = 0;
                if findings.full() {
                    return Ok(());
                }
            }
            offset += 1;
        }
    }
    finish(&mut token, start, length, findings)?;
    Ok(())
}

fn check_tree(
    ctx: &Ctx,
    repo: &Repo,
    old: Option<&Snap>,
    new: &Snap,
    rev: &str,
    changes: Option<&[crate::changes::EntryChange]>,
) -> Result<()> {
    if repo.p.is_overlay() {
        return Ok(());
    }
    let key = project_key(repo)?;
    let hashes = index(ctx, repo, &key)?;
    if hashes.hashes.is_empty() {
        return Ok(());
    }
    let approvals = allowed(repo)?;
    let mut findings = Findings::default();
    check_indexed(old, new, rev, &key, &hashes, &approvals, changes, &mut findings)?;
    findings.into_result()
}

#[allow(clippy::too_many_arguments)]
fn check_indexed(
    old: Option<&Snap>,
    new: &Snap,
    rev: &str,
    key: &[u8],
    hashes: &Index,
    approvals: &BTreeSet<(String, String)>,
    changes: Option<&[crate::changes::EntryChange]>,
    findings: &mut Findings,
) -> Result<()> {
    let files = match old {
        Some(old) => match changes {
            Some(list) => crate::diff::file_diffs(old, new, list)?,
            None => crate::diff::file_diffs(old, new, &crate::changes::file_changes(old, new)?)?,
        },
        None => crate::overlay::files_of(new)?
            .into_iter()
            .map(|path| {
                let meta = fsutil::lmeta(new, &path).context("secret check file disappeared")?;
                Ok(crate::diff::FileDiff { old: None, new: Some(crate::diff::side_of(new, &path, &meta)?) })
            })
            .collect::<Result<Vec<_>>>()?,
    };
    for file in files {
        if findings.full() {
            break;
        }
        let Some(side) = &file.new else { continue };
        if side.big.is_some() {
            scan_large(new, &side.path, key, hashes, approvals, rev, findings)?;
            continue;
        }
        let old = file.old.as_ref().map(|s| String::from_utf8_lossy(&s.data)).unwrap_or_default();
        let new = String::from_utf8_lossy(&side.data);
        let diff = similar::TextDiff::from_lines(old.as_ref(), new.as_ref());
        for change in diff.iter_all_changes().filter(|c| c.tag() == similar::ChangeTag::Insert) {
            let line = change.new_index().unwrap_or(0) + 1;
            for hash in matches_line(key, hashes, change.value()) {
                if !approvals.contains(&(side.path.clone(), hash.clone())) {
                    findings.record(&side.path, line.to_string(), hash, rev);
                    if findings.full() {
                        break;
                    }
                }
            }
            if findings.full() {
                break;
            }
        }
    }
    Ok(())
}

pub fn check_between(ctx: &Ctx, repo: &Repo, old: &Snap, new: &Snap, rev: &str) -> Result<()> {
    check_tree(ctx, repo, Some(old), new, rev, None)
}

/// `check_between` for a caller that already computed `file_changes(old, new)`.
pub fn check_changes(
    ctx: &Ctx,
    repo: &Repo,
    old: &Snap,
    new: &Snap,
    rev: &str,
    changes: &[crate::changes::EntryChange],
) -> Result<()> {
    check_tree(ctx, repo, Some(old), new, rev, Some(changes))
}

/// One operation uses one current source index, then checks each state's changed files.
/// This cache never crosses a command boundary or skips a state with inserted secret bytes.
pub fn check_states<'a>(ctx: &Ctx, repo: &Repo, states: impl IntoIterator<Item = &'a str>) -> Result<()> {
    let mut states = states.into_iter().peekable();
    if repo.p.is_overlay() || states.peek().is_none() {
        return Ok(());
    }
    let key = project_key(repo)?;
    let hashes = index(ctx, repo, &key)?;
    if hashes.hashes.is_empty() {
        return Ok(());
    }
    let approvals = allowed(repo)?;
    let mut findings = Findings::default();
    for state in states {
        if findings.full() {
            break;
        }
        let record = repo.state(state)?;
        let root = repo.state_src(state)?;
        let old = record.parents.first().map(|parent| repo.state_src(parent)).transpose()?;
        check_indexed(old.as_ref(), &root, state, &key, &hashes, &approvals, None, &mut findings)?;
    }
    findings.into_result()
}

/// A folder export sends only the selected tree, including unchanged files.
pub fn check_contents(ctx: &Ctx, repo: &Repo, state: &str) -> Result<()> {
    check_tree(ctx, repo, None, &repo.state_src(state)?, state, None)
}

/// Exports include history, so inspect every state that can leave the machine. A state with a
/// Git commit came from Git or passed this check when it was exported, and so did its ancestors:
/// the walk stops there. A push then checks its new states with one index, not the whole
/// history of the line with a new index for each state (minutes in a long history).
pub fn check_history(ctx: &Ctx, repo: &Repo, state: &str) -> Result<()> {
    let mut pending = vec![state.to_string()];
    let mut seen = BTreeSet::new();
    let mut new = Vec::new();
    while let Some(id) = pending.pop() {
        if !seen.insert(id.clone()) || repo.p.db.git_commit_of(&id)?.is_some() {
            continue;
        }
        pending.extend(repo.state(&id)?.parents);
        new.push(id);
    }
    let _t = crate::trace::span(format!("secret check of {} new states", new.len()));
    check_states(ctx, repo, new.iter().map(String::as_str))
}

pub fn declassify(ctx: &Ctx, repo: &Repo, scope: &str, state: &str) -> Result<crate::model::DraftRecord> {
    if !repo.is_admin(ctx) {
        bail!("declassification requires the admin role");
    }
    let (path, prefix) = scope.rsplit_once('@').context("use --declassify <path>@<id> from the refusal")?;
    fsutil::check_rel(path)?;
    if prefix.len() != 16 || !prefix.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("declassify id must contain 16 hexadecimal characters");
    }
    let key = project_key(repo)?;
    let hashes = index(ctx, repo, &key)?;
    let found: Vec<_> = hashes.hashes.iter().filter(|h| h.starts_with(prefix)).collect();
    if found.len() != 1 {
        bail!("declassify id is unknown or ambiguous; repeat the refused operation");
    }
    let payload = serde_json::json!({"declassify":{"path":path,"hmac":found[0]}});
    let mut rec = crate::attestation::record(repo, state, "approval", &serde_json::to_vec(&payload)?)?;
    rec.data["declassify"] = payload["declassify"].clone();
    Ok(rec)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn candidates_and_exact_tokens() {
        let key = [7; 32];
        let mut index = Index::default();
        add_values(&key, b"A=sk-real_123456789\nB=abcdefghijklmnop\nC=123456789012345\nD=12345678901234567890\n", &mut index);
        assert!(index.hashes.contains(&digest(&key, b"sk-real_123456789")));
        assert!(!index.hashes.contains(&digest(&key, b"abcdefghijklmnop")));
        assert!(!index.hashes.contains(&digest(&key, b"123456789012345")));
        assert!(index.hashes.contains(&digest(&key, b"12345678901234567890")));
        add_values(&key, b"\xff\nTOKEN=sk_binary_1234567890\n", &mut index);
        assert!(index.hashes.contains(&digest(&key, b"sk_binary_1234567890")));
        assert!(candidate("abcdefghijklmnopqrst"));
        assert!(!candidate("abcdefghijklmnopqrs"));
        assert_eq!(matches_line(&key, &index, "password=sk-real_123456789").len(), 1);
        assert!(matches_line(&key, &index, "prefixsk-real_123456789suffix").is_empty());
        assert_eq!(matches_line(&key, &index, "'sk-real_123456789'").len(), 1);
    }
    #[test]
    fn whole_file_limit_and_quotes() {
        let key = [9; 32];
        let mut index = Index::default();
        add_values(&key, b"TOKEN='aBcd_1234567890'\n", &mut index);
        assert!(index.hashes.contains(&digest(&key, b"aBcd_1234567890")));
        add_values(&key, &vec![b'_'; 4097], &mut index);
        assert!(!index.hashes.contains(&digest(&key, &vec![b'_'; 4097])));
    }

    #[test]
    fn findings_single_keeps_legacy_format_and_caps_at_max() {
        let mut single = Findings::default();
        single.record("src/a.rs", "7".into(), "0123456789abcdef0123456789abcdef".into(), "rev1234");
        let msg = single.into_result().unwrap_err().to_string();
        assert!(msg.starts_with("secret detected at src/a.rs:7; declassify id src/a.rs@0123456789abcdef;"));
        assert!(msg.contains("layr approve --declassify 'src/a.rs@0123456789abcdef' rev1234"));

        let mut many = Findings::default();
        // Duplicates of the same (path, hmac) do not consume extra slots.
        for _ in 0..3 {
            many.record("dup.txt", "1".into(), "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(), "rev1");
        }
        for i in 1..25 {
            many.record(&format!("file-{i}.txt"), i.to_string(), format!("{i:016x}0000000000000000"), "rev2");
        }
        assert!(many.full());
        let msg = many.into_result().unwrap_err().to_string();
        assert!(msg.contains(&format!("{MAX_FINDINGS} secrets detected (stopped after {MAX_FINDINGS} distinct findings; more may exist):")));
        assert!(msg.contains("dup.txt:1; declassify id dup.txt@aaaaaaaaaaaaaaaa;"));
        assert!(msg.contains("file-19.txt:19; declassify id file-19.txt@0000000000000013;"));
        assert!(!msg.contains("file-20.txt"), "findings beyond MAX_FINDINGS are not listed");
    }

    fn make_test_repo() -> Result<(std::path::PathBuf, Ctx, std::path::PathBuf)> {
        let root = std::env::temp_dir().join(format!("layr-secrets-test-{}", crate::ids::new_id()));
        std::fs::create_dir_all(&root)?;
        let root = std::fs::canonicalize(&root)?;
        let caller = crate::ctx::Caller::from_uid(rustix::process::getuid().as_raw());
        let mut ctx = Ctx {
            store: crate::store::Store::open(&root)?,
            caller,
            cwd: root.clone(),
            env: Default::default(),
            out: std::cell::RefCell::new(Box::new(std::io::sink())),
            author: Default::default(),
            captures: Default::default(),
        };
        let run = |ctx: &Ctx, args: &[&str]| -> Result<()> {
            let owned: Vec<String> = args.iter().map(|s| s.to_string()).collect();
            let code = crate::cmd::run(ctx, &owned)?;
            anyhow::ensure!(code == 0, "command {args:?} exited with {code}");
            Ok(())
        };
        run(&ctx, &["init", "p", "-q"])?;
        ctx.cwd = root.join("projects/p/lines/main");
        run(&ctx, &["line", "new", "work", "-q"])?;
        let work_dir = root.join("projects/p/lines/work");
        ctx.cwd = work_dir.clone();
        std::fs::write(work_dir.join("README.md"), "init\n")?;
        run(&ctx, &["add", "README.md"])?;
        run(&ctx, &["save", "-m", "init", "-q"])?;
        Ok((root, ctx, work_dir))
    }

    #[test]
    fn secret_index_off_skips_overlay_while_default_still_blocks() -> Result<()> {
        let (root, ctx, main_dir) = make_test_repo()?;
        let result = (|| -> Result<()> {
            let run = |args: &[&str]| -> Result<()> {
                let owned: Vec<String> = args.iter().map(|s| s.to_string()).collect();
                let code = crate::cmd::run(&ctx, &owned)?;
                anyhow::ensure!(code == 0, "command {args:?} exited with {code}");
                Ok(())
            };
            // Create two overlays: `code` (non-secret patches) and `creds` (default secret-index=on).
            run(&["overlay", "create", "code", "-q"])?;
            run(&["overlay", "create", "creds", "-q"])?;

            // Put a KEY=VALUE token in `code`.
            run(&["overlay", "use", "code", "-q"])?;
            std::fs::write(main_dir.join("app.js"), "TOKEN=sk_code_overlay_value_12345\n")?;
            run(&["overlay", "move", "code", "app.js"])?;
            run(&["save", "--to", "code", "-m", "code overlay", "-q"])?;

            // Put a real secret in `creds`.
            run(&["overlay", "use", "creds", "-q"])?;
            std::fs::write(main_dir.join(".env"), "API_KEY=sk_real_secret_value_98765\n")?;
            run(&["overlay", "move", "creds", ".env"])?;
            run(&["save", "--to", "creds", "-m", "creds overlay", "-q"])?;

            run(&["overlay", "use", "main", "-q"])?;

            // Turn secret indexing off for `code` only.
            run(&["overlay", "set", "code", "--secret-index", "off"])?;

            // Commit a shared file containing `code`'s token: must be ALLOWED because `code` has secret_index=false.
            std::fs::write(main_dir.join("docs.txt"), "example: sk_code_overlay_value_12345\n")?;
            run(&["add", "docs.txt"])?;
            run(&["save", "-m", "shared doc with code token", "-q"])?;

            {
                let repo = Repo::open(&ctx, "p")?;
                let head = repo.p.db.line_by_name("work")?.context("work line")?.head;
                check_history(&ctx, &repo, &head)?;

                // Verify `creds` (default secret_index=true) is still indexed and blocks leaks.
                let key = project_key(&repo)?;
                let idx = index(&ctx, &repo, &key)?;
                assert!(!idx.hashes.contains(&digest(&key, b"sk_code_overlay_value_12345")));
                assert!(idx.hashes.contains(&digest(&key, b"sk_real_secret_value_98765")));
            }

            // Turning secret-index back on for `code` re-indexes its values and rejects the shared history.
            run(&["overlay", "set", "code", "--secret-index", "on"])?;
            let repo = Repo::open(&ctx, "p")?;
            let head = repo.p.db.line_by_name("work")?.context("work line")?.head;
            let err = check_history(&ctx, &repo, &head).unwrap_err().to_string();
            assert!(err.contains("docs.txt"), "expected docs.txt in refusal: {err}");
            Ok(())
        })();
        drop(ctx);
        let _ = crate::fs::remove(&root);
        result
    }

    #[test]
    fn check_states_and_history_report_multiple_distinct_findings_in_one_pass() -> Result<()> {
        let (root, ctx, main_dir) = make_test_repo()?;
        let result = (|| -> Result<()> {
            let run = |args: &[&str]| -> Result<()> {
                let owned: Vec<String> = args.iter().map(|s| s.to_string()).collect();
                let code = crate::cmd::run(&ctx, &owned)?;
                anyhow::ensure!(code == 0, "command {args:?} exited with {code}");
                Ok(())
            };
            // First commit shared files across two states BEFORE creating the creds overlay, so save itself
            // does not block them and `check_history`/`check_states` scans both states in one pass.
            std::fs::write(
                main_dir.join("first.txt"),
                "one=sk_multi_secret_alpha_11111\ntwo=sk_multi_secret_beta_22222\n",
            )?;
            run(&["add", "first.txt"])?;
            run(&["save", "-m", "state one", "-q"])?;

            std::fs::write(main_dir.join("second.txt"), "three=sk_multi_secret_gamma_33333\n")?;
            // Also re-insert alpha into first.txt on another line to verify (path, hmac) deduplication.
            std::fs::write(
                main_dir.join("first.txt"),
                "one=sk_multi_secret_alpha_11111\ntwo=sk_multi_secret_beta_22222\nagain=sk_multi_secret_alpha_11111\n",
            )?;
            run(&["add", "first.txt", "second.txt"])?;
            run(&["save", "-m", "state two", "-q"])?;

            // Now add the creds overlay holding all three secret values.
            run(&["overlay", "create", "creds", "-q"])?;
            run(&["overlay", "use", "creds", "-q"])?;
            std::fs::write(
                main_dir.join(".env"),
                "A=sk_multi_secret_alpha_11111\nB=sk_multi_secret_beta_22222\nC=sk_multi_secret_gamma_33333\n",
            )?;
            run(&["overlay", "move", "creds", ".env"])?;
            run(&["save", "--to", "creds", "-m", "add creds", "-q"])?;
            run(&["overlay", "use", "main", "-q"])?;

            let repo = Repo::open(&ctx, "p")?;
            let head = repo.p.db.line_by_name("work")?.context("work line")?.head;
            let err = check_history(&ctx, &repo, &head).unwrap_err().to_string();
            assert!(err.starts_with("3 secrets detected:"), "expected 3 distinct findings, got:\n{err}");
            assert!(err.contains("first.txt:"), "missing first.txt in:\n{err}");
            assert!(err.contains("second.txt:"), "missing second.txt in:\n{err}");
            assert_eq!(err.matches("layr approve --declassify ").count(), 3, "expected 3 declassify commands in:\n{err}");
            Ok(())
        })();
        drop(ctx);
        let _ = crate::fs::remove(&root);
        result
    }
}
