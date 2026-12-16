//! Shared SQLite `action_cache` table helpers, atomic output writers, binary magic detection,
//! subprocess passthrough, and persisted JSON counter utilities used by both `layr-cc`
//! (`action_cache.rs`) and `layr-rustc` (`rustc_cache.rs`).

use anyhow::{Context, Result};
use layr_core::{now_unix, ProjectDb};
use layr_objects::ObjectId;
use rusqlite::params;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

static COMMON_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

pub(crate) fn resolve_under(cwd: &Path, p: &Path) -> PathBuf {
    if p.is_absolute() { p.to_path_buf() } else { cwd.join(p) }
}

pub(crate) fn action_cache_prefix_totals(db: &ProjectDb, like_pattern: &str) -> Result<(usize, u64)> {
    db.read(|conn| {
        Ok(conn.query_row(
            "SELECT COUNT(*), COALESCE(SUM(bytes), 0) FROM action_cache WHERE key LIKE ?1",
            params![like_pattern],
            |r| Ok((r.get::<_, i64>(0)?.max(0) as usize, r.get::<_, i64>(1)?.max(0) as u64)),
        )?)
    })
}

/// Find the first unescaped rule colon in a Makefile `.d` line (skipping Windows `C:\...` drive colons).
pub(crate) fn find_makefile_rule_colon(line: &str) -> Option<usize> {
    let bytes = line.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            i += 2;
            continue;
        }
        if bytes[i] == b':' {
            if i == 1 && bytes[0].is_ascii_alphabetic() && matches!(bytes.get(2), Some(b'/' | b'\\')) {
                i += 1;
                continue;
            }
            return Some(i);
        }
        i += 1;
    }
    None
}

/// Tokenize the prerequisite list after `:` in a Makefile `.d` rule, unescaping `\ `, `\#`, `\\`, `\:`.
pub(crate) fn tokenize_makefile_prereqs(rest: &str, mut on_tok: impl FnMut(String)) {
    let mut cur = String::new();
    let mut chars = rest.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            if chars.peek().is_some_and(|&n| matches!(n, ' ' | '#' | '\\' | ':')) {
                cur.push(chars.next().unwrap());
                continue;
            }
            cur.push(ch);
        } else if ch.is_ascii_whitespace() {
            if !cur.is_empty() {
                on_tok(std::mem::take(&mut cur));
            }
        } else {
            cur.push(ch);
        }
    }
    if !cur.is_empty() {
        on_tok(cur);
    }
}

pub(crate) fn lookup_action_oid(db: &ProjectDb, key: &str) -> Result<Option<ObjectId>> {
    db.read(|conn| {
        let mut stmt = conn.prepare("SELECT object_id FROM action_cache WHERE key = ?1")?;
        let mut rows = stmt.query(params![key])?;
        if let Some(r) = rows.next()? {
            let s: String = r.get(0)?;
            Ok(ObjectId::from_hex(&s).ok())
        } else {
            Ok(None)
        }
    })
}

pub(crate) fn upsert_action_row(
    db: &ProjectDb,
    key: &str,
    oid: &ObjectId,
    stored_len: i64,
) -> Result<()> {
    let now = now_unix();
    db.write(|tx| {
        tx.execute(
            "INSERT INTO action_cache(key, object_id, bytes, created_at, last_used_at)
             VALUES(?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(key) DO UPDATE SET
                object_id = excluded.object_id,
                bytes = excluded.bytes,
                last_used_at = excluded.last_used_at",
            params![key, oid.to_hex(), stored_len, now, now],
        )?;
        Ok(())
    })
}

/// Expand before option parsing (including values such as `-D @definitions`), only for
/// lookup. The compiler always receives the original argv and reopens the files on a miss.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(crate) struct ResponseFiles(Vec<(PathBuf, String)>);

impl ResponseFiles {
    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(crate) fn expand<'a>(
        args: &'a [String],
        cwd: &Path,
        decode: fn(&str) -> Option<Vec<&str>>,
    ) -> Option<(Cow<'a, [String]>, Self)> {
        if !args.iter().any(|a| a.starts_with('@')) {
            return Some((Cow::Borrowed(args), Self::default()));
        }

        let mut files = Vec::new();
        let mut expanded = Vec::new();
        // Bound total input to the daemon, including repeated references to the same file.
        let mut remaining = 4 * 1024 * 1024u64;
        for arg in args {
            let Some(name) = arg.strip_prefix('@') else {
                expanded.push(arg.clone());
                continue;
            };
            let path = cwd.join(name);
            if name == "-" || name.starts_with('@') || !path.is_file() {
                return None;
            }
            let mut text = String::new();
            fs::File::open(&path).ok()?.take(remaining + 1).read_to_string(&mut text).ok()?;
            remaining = remaining.checked_sub(text.len() as u64)?;
            if text.starts_with('\u{feff}') || text.contains('\0') {
                return None;
            }
            for token in decode(&text)? {
                if token.starts_with('@') {
                    return None; // Compiler-specific nesting and escaping rules.
                }
                expanded.push(token.to_owned());
            }
            files.push((path, blake3::hash(text.as_bytes()).to_hex().to_string()));
        }
        Some((Cow::Owned(expanded), Self(files)))
    }

    /// Never store a build under the lookup key if its arguments changed during compilation.
    pub(crate) fn unchanged(&self) -> bool {
        self.0.iter().all(|(path, digest)| {
            path.is_file() && crate::digest_cache::hash_file_blake3(path).is_ok_and(|h| h == *digest)
        })
    }
}

pub(crate) fn run_passthrough(compiler: &str, args: &[String]) -> Result<i32> {
    let status = Command::new(compiler)
        .args(args)
        .status()
        .with_context(|| format!("exec compiler '{compiler}'"))?;
    Ok(status.code().unwrap_or(1))
}

pub(crate) fn touch_action_keys(db: &ProjectDb, keys: &[&str]) {
    let now = now_unix();
    let _ = db.write(|tx| {
        let mut stmt = tx.prepare_cached("UPDATE action_cache SET last_used_at = ?1 WHERE key = ?2")?;
        for k in keys {
            stmt.execute(params![now, k])?;
        }
        Ok(())
    });
}

pub(crate) fn command_version_output(cmd: &mut Command) -> Option<String> {
    let out = cmd.output().ok()?;
    if !out.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    if !stdout.trim().is_empty() {
        return Some(stdout.trim().to_string());
    }
    let stderr = String::from_utf8_lossy(&out.stderr);
    (!stderr.trim().is_empty()).then(|| stderr.trim().to_string())
}

pub(crate) fn is_native_executable_binary(path: &Path) -> bool {
    let Ok(mut f) = fs::File::open(path) else {
        return false;
    };
    let mut magic = [0u8; 4];
    if f.read_exact(&mut magic).is_err() {
        return false;
    }
    matches!(
        &magic,
        b"\x7fELF"
            | b"\xfe\xed\xfa\xcf"
            | b"\xcf\xfa\xed\xfe"
            | b"\xfe\xed\xfa\xce"
            | b"\xce\xfa\xed\xfe"
            | b"\xca\xfe\xba\xbe"
            | b"\xbe\xba\xfe\xca"
    ) || &magic[..2] == b"MZ"
}

pub(crate) fn write_output_file_atomic(
    path: &Path,
    bytes: &[u8],
    tag: &str,
    executable: bool,
) -> Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let seq = COMMON_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let file_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("out");
    let tmp = parent.join(format!(
        ".{file_name}.{tag}.{}.{}.tmp",
        std::process::id(),
        seq
    ));
    let mut file = fs::File::create_new(&tmp).with_context(|| format!("create temp {}", tmp.display()))?;
    let written = file.write_all(bytes);
    #[cfg(unix)]
    if executable {
        use std::os::unix::fs::PermissionsExt;
        let _ = file.set_permissions(fs::Permissions::from_mode(0o755));
    }
    #[cfg(not(unix))]
    let _ = executable;
    drop(file);
    if let Err(e) = written.and_then(|_| fs::rename(&tmp, path)) {
        let _ = fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("write {} via {}", path.display(), tmp.display()));
    }
    Ok(())
}

pub(crate) fn read_json_file<T: DeserializeOwned + Default>(path: &Path) -> T {
    fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

pub(crate) fn write_json_file<T: Serialize>(path: &Path, value: &T, tag: &str) {
    if let Ok(bytes) = serde_json::to_vec(value) {
        let _ = write_output_file_atomic(path, &bytes, tag, false);
    }
}

pub(crate) fn exec_with_passthrough(
    args: &[String],
    detailed: impl FnOnce() -> Result<crate::action_cache::ActionExecOutcome>,
) -> i32 {
    match detailed() {
        Ok(outcome) => outcome.exit_code(),
        Err(_) => {
            if args.is_empty() {
                return 1;
            }
            run_passthrough(&args[0], &args[1..]).unwrap_or(1)
        }
    }
}

pub(crate) fn fetch_remote_verified<T>(
    pool: &layr_objects::ObjectPool,
    remote: Option<&dyn crate::action_cache::ActionCacheRemote>,
    key: &str,
    skip_oid: Option<ObjectId>,
    decode: impl FnOnce(&[u8]) -> Result<T>,
    on_error: impl FnOnce(),
) -> Option<(ObjectId, usize, T)> {
    let rem = remote?;
    match rem.get_action(key) {
        crate::action_cache::RemoteActionGet::Hit(expected_oid, raw) if skip_oid != Some(expected_oid) => {
            if let Ok(decoded) = decode(&raw)
                && let Ok(stored_oid) = pool.put_blob(&raw)
                && stored_oid == expected_oid
            {
                return Some((stored_oid, raw.len(), decoded));
            }
            on_error();
        }
        crate::action_cache::RemoteActionGet::Error => on_error(),
        crate::action_cache::RemoteActionGet::Hit(..) | crate::action_cache::RemoteActionGet::Miss => {}
    }
    None
}

pub(crate) fn read_json_counters<T: DeserializeOwned + Default>(
    db: &ProjectDb,
    file_name: &str,
) -> T {
    read_json_file(&db.path().with_file_name(file_name))
}

// Each compiler wrapper is a separate process. Lock a stable sibling because
// the JSON file itself is replaced atomically on every update.
fn lock_counters(db: &ProjectDb, file_name: &str) -> Result<fs::File> {
    let path = db.path().with_file_name(file_name).with_extension("lock");
    let file = fs::File::options().create(true).truncate(false).read(true).write(true).open(path)?;
    file.lock()?;
    Ok(file)
}

pub(crate) fn write_json_counters<T: Serialize>(
    db: &ProjectDb,
    file_name: &str,
    value: &T,
) -> Result<()> {
    let _guard = lock_counters(db, file_name)?;
    write_json_counters_unlocked(db, file_name, value)
}

pub(crate) fn update_json_counters<T: Serialize + DeserializeOwned + Default>(
    db: &ProjectDb,
    file_name: &str,
    mutate: impl FnOnce(&mut T),
) -> Result<()> {
    let _guard = lock_counters(db, file_name)?;
    let mut cur: T = read_json_counters(db, file_name);
    mutate(&mut cur);
    write_json_counters_unlocked(db, file_name, &cur)
}

fn write_json_counters_unlocked<T: Serialize>(
    db: &ProjectDb,
    file_name: &str,
    value: &T,
) -> Result<()> {
    let path = db.path().with_file_name(file_name);
    write_output_file_atomic(&path, &serde_json::to_vec(value)?, "stats", false)
}

#[cfg(test)]
mod response_tests;
