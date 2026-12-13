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

pub(crate) fn read_json_counters<T: DeserializeOwned + Default>(
    db: &ProjectDb,
    file_name: &str,
) -> T {
    let path: PathBuf = db.path().with_file_name(file_name);
    fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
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
