//! Per-project SQLite WAL database (`~/.layr/projects/<project>/meta.sqlite`).
//! Enforces the Millisecond-Transaction Invariant (ADR-0002): transactions hold locks
//! ONLY for pure metadata reads/writes, never across filesystem scans, builds, or network I/O.

use anyhow::{Context, Error, Result, anyhow, bail};
use layr_objects::{
    cost::{self, Cost, inc},
    fsutil::{ensure_parent_dir, unpoison},
};
use rusqlite::{
    Connection, ErrorCode, MAIN_DB, OpenFlags, OptionalExtension, Params, Result as SqlResult, Row, Transaction,
    TransactionBehavior,
    backup::Backup,
    config::DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE,
    ffi, params,
    trace::{TraceEvent, TraceEventCodes},
};
#[cfg(unix)]
use rusqlite::{DEFAULT_NAME, FileControl::HasMoved};
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::{
    env::temp_dir,
    fmt,
    fs::{DirBuilder, File, OpenOptions, canonicalize, metadata, remove_dir_all, symlink_metadata},
    io::{ErrorKind::*, Read, Seek, SeekFrom::Start, Write, copy},
    path::{Path, PathBuf},
    process::id,
    result::Result as StdResult,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicU64, Ordering::Relaxed},
    },
    thread::sleep,
    time::{Duration, Instant},
};

const RO_URI_FLAGS: OpenFlags =
    OpenFlags::SQLITE_OPEN_READ_ONLY.union(OpenFlags::SQLITE_OPEN_URI).union(OpenFlags::SQLITE_OPEN_NO_MUTEX);
const RW_EXISTING_FLAGS: OpenFlags = OpenFlags::SQLITE_OPEN_READ_WRITE.union(OpenFlags::SQLITE_OPEN_NO_MUTEX);

fn attach_cost_trace(conn: &mut Connection) {
    inc(Cost::DbOpens);
    if cost::is_enabled() {
        let _ = conn.trace_v2(
            TraceEventCodes::SQLITE_TRACE_STMT,
            Some(|_: TraceEvent<'_>| {
                inc(Cost::SqlStatements);
            }),
        );
    }
}

fn configure_conn(conn: &mut Connection, timeout: Duration, rw: bool) -> Result<()> {
    attach_cost_trace(conn);
    conn.busy_timeout(timeout)?;
    if rw {
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
    }
    Ok(())
}

/// Enforce a monotonic wall-clock busy deadline on all OSes: SQLite's default `busy_timeout`
/// sums nominal `nanosleep` durations and can stretch to ~2x wall time under macOS/VM timer
/// coalescing when a lock is held across the full timeout.
fn set_busy_deadline(conn: &mut Connection, deadline: Instant) -> SqlResult<()> {
    conn.busy_handler(Some(move |n: i32| {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return false;
        }
        sleep(Duration::from_millis(100u64.min(1 << n.clamp(0, 7))).min(rem));
        true
    }))
}

const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

type SweepPin = (Option<(u64, u64)>, Option<(u64, u64)>);

/// A handle to one project database. Clones share one reusable connection, so a command that
/// opens its `Repo` once opens SQLite once. Every `read`/`write` call still runs in autocommit
/// mode or in its own short transaction: no transaction, and so no snapshot, spans two calls,
/// and each call sees every commit made before it starts, exactly like a fresh connection.
#[derive(Clone)]
pub struct ProjectDb {
    path: PathBuf,
    shared: Arc<Mutex<Option<SharedConn>>>,
    sweep_pin: Option<SweepPin>,
}

/// The reusable connection and the identity of the file it opened, so a replaced
/// `meta.sqlite` (project removed and created again) is never served from the old file.
struct SharedConn {
    conn: Connection,
    file: (u64, u64),
}

impl fmt::Debug for ProjectDb {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProjectDb").field("path", &self.path).finish()
    }
}

#[cfg(unix)]
fn file_identity(path: &Path) -> Option<(u64, u64)> {
    symlink_metadata(path).ok().filter(|m| m.is_file()).map(|m| (m.dev(), m.ino()))
}

// Without a stable file identity on non-Unix, with_conn opens a fresh connection rather
// than risking reads against a replaced project database.
#[cfg(not(unix))]
fn file_identity(_: &Path) -> Option<(u64, u64)> {
    None
}

#[cfg(unix)]
fn db_ids(path: &Path) -> SweepPin {
    let dir = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    (file_identity(path), metadata(dir).ok().filter(|m| m.is_dir()).map(|m| (m.dev(), m.ino())))
}

#[cfg(not(unix))]
fn db_ids(_: &Path) -> SweepPin {
    (None, None)
}

pub const CACHE_FORMAT_TREE: &str = "tree";
pub const CACHE_FORMAT_EROFS: &str = "erofs";
pub const CACHE_FORMAT_EXT4: &str = "ext4";

pub fn default_cache_format() -> String {
    CACHE_FORMAT_TREE.to_string()
}

/// A prepared cache root. Only the metadata write runs under SQLite's writer lock.
pub struct WarmCacheAttach {
    pub cache_name: String,
    pub os: String,
    pub arch: String,
    pub toolchain: String,
    pub format: String,
    pub tree_id: layr_objects::ObjectId,
    pub baseline_mtime: i64,
    pub bytes: u64,
}

/// Update `last_used_at` for one or more `action_cache` keys inside an active write transaction.
pub fn touch_action_cache_tx(tx: &Transaction<'_>, keys: &[&str], now: i64) -> SqlResult<()> {
    let mut stmt = tx.prepare_cached("UPDATE action_cache SET last_used_at = ?1 WHERE key = ?2")?;
    for k in keys {
        stmt.execute(params![now, k])?;
    }
    Ok(())
}

pub fn commit_parents_json_conn(conn: &Connection, oid: &str) -> SqlResult<Option<String>> {
    conn.prepare_cached("SELECT parents_json FROM commits WHERE oid = ?1")?.query_row([oid], |r| r.get(0)).optional()
}

pub fn layer_visibility_conn(conn: &Connection, name: &str) -> SqlResult<Option<String>> {
    conn.prepare_cached("SELECT visibility FROM layers WHERE name = ?1")?.query_row([name], |r| r.get(0)).optional()
}

pub fn line_heads_json_conn(conn: &Connection, name: &str) -> SqlResult<Option<String>> {
    conn.prepare_cached("SELECT layer_heads_json FROM lines WHERE name = ?1")?.query_row([name], |r| r.get(0)).optional()
}

pub fn ref_is_protected_conn(conn: &Connection, ref_name: &str) -> SqlResult<bool> {
    conn.prepare_cached("SELECT EXISTS(SELECT 1 FROM protections WHERE ref_name = ?1)")?.query_row([ref_name], |r| r.get(0))
}

pub fn main_ref_oid_conn(conn: &Connection) -> SqlResult<Option<String>> {
    conn.prepare_cached("SELECT target_oid FROM refs WHERE layer = 'main' AND name = 'refs/heads/main'")?
        .query_row([], |r| r.get(0))
        .optional()
}

pub fn update_line_active_epoch_tx(tx: &Transaction<'_>, name: &str, epoch: i64) -> SqlResult<usize> {
    tx.execute("UPDATE lines SET active_epoch = ?1 WHERE name = ?2", params![epoch, name])
}

/// Delete one `(commit_oid, cache_name, os, arch, toolchain)` row from `cache_entries`.
pub fn delete_cache_entry_tx(
    tx: &Transaction<'_>,
    commit_oid: &str,
    cache_name: &str,
    os: &str,
    arch: &str,
    toolchain: &str,
) -> SqlResult<usize> {
    tx.execute(
        "DELETE FROM cache_entries WHERE commit_oid=?1 AND cache_name=?2 AND os=?3 AND arch=?4 AND toolchain=?5",
        params![commit_oid, cache_name, os, arch, toolchain],
    )
}

/// Allocate the next monotonic merge-queue sequence number inside an active write transaction.
pub fn next_queue_seq_tx(tx: &Transaction<'_>) -> Result<i64> {
    Ok(tx.query_row("SELECT COALESCE(MAX(queue_seq), 0) FROM changes", [], |r| r.get::<_, i64>(0))?.saturating_add(1))
}

/// Update `key_id` and `wrapped_keys_json` for a layer inside an active write transaction.
pub fn set_layer_keys_tx(tx: &Transaction<'_>, layer_name: &str, key_id: &str, wrapped_keys_json: &str) -> SqlResult<usize> {
    tx.execute(
        "UPDATE layers SET key_id = ?1, wrapped_keys_json = ?2 WHERE name = ?3",
        params![key_id, wrapped_keys_json, layer_name],
    )
}

/// Advance a line's `layer_heads_json` while recording `pending_from_heads_json` on first move.
pub fn advance_line_heads_tx(
    tx: &Transaction<'_>,
    line_name: &str,
    new_heads_json: &str,
    old_heads_json: &str,
) -> SqlResult<usize> {
    tx.execute(
        "UPDATE lines SET layer_heads_json = ?1, pending_from_heads_json = COALESCE(pending_from_heads_json, ?2), write_activity_gen = write_activity_gen + 1 WHERE name = ?3",
        params![new_heads_json, old_heads_json, line_name],
    )
}

impl WarmCacheAttach {
    pub fn effective_format(&self) -> &str {
        if self.format.is_empty() { CACHE_FORMAT_TREE } else { &self.format }
    }

    pub fn record_tx(&self, tx: &Transaction<'_>, commit: &str, created: i64, used: i64) -> Result<()> {
        tx.execute(
            "INSERT INTO cache_entries(commit_oid, cache_name, os, arch, toolchain, tree_id, baseline_mtime, bytes, created_at, last_used_at, format)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
             ON CONFLICT(commit_oid, cache_name, os, arch, toolchain)
             DO UPDATE SET tree_id=excluded.tree_id, baseline_mtime=excluded.baseline_mtime, bytes=excluded.bytes,
               format=excluded.format,
               created_at=MAX(cache_entries.created_at, excluded.created_at), last_used_at=MAX(cache_entries.last_used_at, excluded.last_used_at)",
            params![commit, self.cache_name, self.os, self.arch, self.toolchain,
                self.tree_id.to_hex(), self.baseline_mtime, self.bytes as i64, created, used, self.effective_format()],
        ).with_context(|| format!("publish cache '{}'", self.cache_name))?;
        Ok(())
    }

    /// Apply a synced cache entry with the same precedence as S3 snapshot merge: newer `created_at`
    /// wins, clean `<tc>` beats `v3/<tc>` on equal-second ties, losing arrivals are ignored (while
    /// advancing `last_used_at` if newer), and a winning arrival deletes any redundant sibling spelling.
    pub fn apply_synced_tx(&self, tx: &Transaction<'_>, commit: &str, created: i64, used: i64) -> Result<()> {
        let raw = self.toolchain.strip_prefix("v3/").unwrap_or(&self.toolchain);
        let is_clean = raw.len() == self.toolchain.len();
        let sibling = if is_clean { format!("v3/{raw}") } else { raw.to_owned() };
        let existing: Vec<(String, i64, i64)> = {
            let mut stmt = tx.prepare(
                "SELECT toolchain, created_at, last_used_at FROM cache_entries
                 WHERE commit_oid=?1 AND cache_name=?2 AND os=?3 AND arch=?4 AND toolchain IN (?5, ?6)",
            )?;
            let rows = stmt.query_map(params![commit, self.cache_name, self.os, self.arch, self.toolchain, sibling], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })?;
            rows.collect::<SqlResult<_>>()?
        };
        let mut max_used = used;
        let mut winner: Option<&(String, i64, i64)> = None;
        for row in &existing {
            max_used = max_used.max(row.2);
            let beats_incoming = row.1 > created || (row.1 == created && row.0 != self.toolchain && !is_clean);
            if beats_incoming && winner.is_none_or(|w| row.1 > w.1 || (row.1 == w.1 && !row.0.starts_with("v3/"))) {
                winner = Some(row);
            }
        }
        let delete = |toolchain: &str| delete_cache_entry_tx(tx, commit, &self.cache_name, &self.os, &self.arch, toolchain);
        if let Some((win_tc, _, win_used)) = winner {
            delete(if win_tc == &self.toolchain { &sibling } else { &self.toolchain })?;
            if max_used > *win_used {
                tx.execute(
                    "UPDATE cache_entries SET last_used_at=?1 WHERE commit_oid=?2 AND cache_name=?3 AND os=?4 AND arch=?5 AND toolchain=?6",
                    params![max_used, commit, self.cache_name, self.os, self.arch, win_tc],
                )?;
            }
            return Ok(());
        }
        delete(&sibling)?;
        self.record_tx(tx, commit, created, max_used)
    }
}

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS layers (
    name TEXT PRIMARY KEY,
    visibility TEXT NOT NULL,
    key_id TEXT,
    wrapped_keys_json TEXT NOT NULL DEFAULT '[]',
    paths_json TEXT NOT NULL DEFAULT '[]',
    remote_url TEXT,
    created_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS commits (
    oid TEXT PRIMARY KEY,
    layer TEXT NOT NULL,
    change_id TEXT NOT NULL,
    parents_json TEXT NOT NULL,
    tree_id TEXT NOT NULL,
    on_base TEXT,
    author TEXT NOT NULL,
    message_blob BLOB NOT NULL,
    has_conflicts INTEGER NOT NULL DEFAULT 0,
    conflict_paths_json TEXT NOT NULL DEFAULT '[]',
    timestamp INTEGER NOT NULL,
    raw_git BLOB
);
CREATE INDEX IF NOT EXISTS idx_commits_layer ON commits(layer);
CREATE INDEX IF NOT EXISTS idx_commits_change ON commits(change_id);

CREATE TABLE IF NOT EXISTS refs (
    layer TEXT NOT NULL,
    name TEXT NOT NULL,
    target_oid TEXT NOT NULL,
    immutable INTEGER NOT NULL DEFAULT 0,
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (layer, name)
);

CREATE TABLE IF NOT EXISTS lines (
    name TEXT PRIMARY KEY,
    path TEXT NOT NULL,
    mount_kind TEXT NOT NULL DEFAULT 'native',
    layer_heads_json TEXT NOT NULL,
    active_epoch INTEGER NOT NULL DEFAULT 0,
    attached_ref TEXT,
    change_id TEXT NOT NULL,
    dirty_paths_json TEXT NOT NULL DEFAULT '[]',
    unlanded_paths_json TEXT NOT NULL DEFAULT '[]',
    pending_from_heads_json TEXT,
    pending_git_only INTEGER NOT NULL DEFAULT 0,
    storage_id TEXT,
    is_attached INTEGER NOT NULL DEFAULT 0,
    created_at INTEGER NOT NULL,
    write_activity_at INTEGER,
    write_activity_gen INTEGER NOT NULL DEFAULT 0
);

-- Lines moved out of `lines` by `layr sys archive`. `row_json` is the original `lines` row,
-- column by column; `archive_dir` is relative to the project folder.
CREATE TABLE IF NOT EXISTS archived_lines (
    name TEXT PRIMARY KEY,
    row_json TEXT NOT NULL,
    archive_dir TEXT NOT NULL,
    archived_at INTEGER NOT NULL,
    last_activity INTEGER NOT NULL,
    dirty_paths INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE IF NOT EXISTS cache_entries (
    commit_oid TEXT NOT NULL,
    cache_name TEXT NOT NULL,
    os TEXT NOT NULL,
    arch TEXT NOT NULL,
    toolchain TEXT NOT NULL,
    tree_id TEXT NOT NULL,
    baseline_mtime INTEGER NOT NULL,
    bytes INTEGER NOT NULL,
    created_at INTEGER NOT NULL,
    last_used_at INTEGER NOT NULL,
    format TEXT NOT NULL DEFAULT 'tree',
    PRIMARY KEY (commit_oid, cache_name, os, arch, toolchain)
);
CREATE INDEX IF NOT EXISTS idx_cache_lru ON cache_entries(last_used_at);

CREATE INDEX IF NOT EXISTS idx_cache_platform ON cache_entries(cache_name, os, arch, toolchain);

-- Local log handles are never included in a peer metadata snapshot.
CREATE TABLE IF NOT EXISTS run_logs (
    seq INTEGER PRIMARY KEY,
    commit_oid TEXT NOT NULL,
    object_id TEXT NOT NULL,
    run_id TEXT,
    report TEXT,
    work_input TEXT
);
CREATE UNIQUE INDEX IF NOT EXISTS run_log_ids ON run_logs(run_id);

CREATE TABLE IF NOT EXISTS action_cache (
    key TEXT PRIMARY KEY,
    object_id TEXT NOT NULL,
    bytes INTEGER NOT NULL,
    created_at INTEGER NOT NULL,
    last_used_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS changes (
    id TEXT PRIMARY KEY,
    change_id TEXT NOT NULL,
    target_ref TEXT NOT NULL,
    head_oid TEXT NOT NULL,
    source_head_oid TEXT,
    expected_target_oid TEXT,
    paths_json TEXT NOT NULL DEFAULT '[]',
    title TEXT NOT NULL,
    description TEXT NOT NULL DEFAULT '',
    status TEXT NOT NULL,
    author_peer TEXT NOT NULL,
    queue_seq INTEGER,
    queued_at INTEGER,
    updated_ms INTEGER NOT NULL DEFAULT 0,
    expect_ms INTEGER NOT NULL DEFAULT 0,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_changes_status ON changes(status);

CREATE TABLE IF NOT EXISTS attachments (
    id TEXT PRIMARY KEY,
    target_kind TEXT NOT NULL,
    target_id TEXT NOT NULL,
    kind TEXT NOT NULL,
    author_peer TEXT NOT NULL,
    signature TEXT NOT NULL,
    payload_json TEXT NOT NULL,
    blobs_json TEXT NOT NULL DEFAULT '[]',
    created_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_attachments_target ON attachments(target_kind, target_id);
CREATE INDEX IF NOT EXISTS idx_attachments_kind_created ON attachments(kind, created_at DESC);

CREATE TABLE IF NOT EXISTS protections (
    ref_name TEXT PRIMARY KEY,
    checks_json TEXT NOT NULL DEFAULT '[]',
    require_approval INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE IF NOT EXISTS op_log (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    op_id TEXT NOT NULL,
    kind TEXT NOT NULL,
    summary TEXT NOT NULL,
    before_json TEXT NOT NULL,
    after_json TEXT NOT NULL,
    created_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS peers (
    peer_id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    pub_sign TEXT NOT NULL,
    pub_box TEXT NOT NULL,
    caps_json TEXT NOT NULL DEFAULT '[]',
    added_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS layer_pins (
    layer TEXT NOT NULL,
    path_glob TEXT NOT NULL,
    pinned_at INTEGER NOT NULL,
    PRIMARY KEY(layer, path_glob)
);

CREATE TABLE IF NOT EXISTS git_ref_state (
    ref_name TEXT PRIMARY KEY,
    pending_oid TEXT
);
"#;

const STAT_CACHE_DDL: &str = "CREATE TABLE IF NOT EXISTS stat_cache (
    line_name TEXT NOT NULL, path TEXT NOT NULL, dev INTEGER NOT NULL, ino INTEGER NOT NULL,
    size INTEGER NOT NULL, mtime_sec INTEGER NOT NULL, mtime_nsec INTEGER NOT NULL,
    ctime_sec INTEGER NOT NULL, ctime_nsec INTEGER NOT NULL, mode INTEGER NOT NULL,
    git_oid TEXT NOT NULL, PRIMARY KEY(line_name, path)
)";

const CACHE_BUCKET_RANK_FROM: &str = "SELECT rowid, last_used_at, created_at,
    ROW_NUMBER() OVER (PARTITION BY cache_name, os, arch,
        CASE WHEN toolchain LIKE 'v3/%' THEN substr(toolchain, 4) ELSE toolchain END
        ORDER BY created_at DESC, last_used_at DESC, rowid DESC) AS rn FROM cache_entries";

pub const CURRENT_SCHEMA_VERSION: i32 = 23;
pub const ATTACHMENT_SELECT_COLS: &str =
    "id, target_kind, target_id, kind, author_peer, signature, payload_json, blobs_json, created_at";

pub fn insert_attachment_ignore_tx(
    tx: &Transaction<'_>,
    id: &str,
    target_kind: &str,
    target_id: &str,
    kind: &str,
    author_peer: &str,
    signature: &str,
    payload_json: &str,
    blobs_json: &str,
    created_at: i64,
) -> Result<usize> {
    Ok(tx.execute(
        "INSERT OR IGNORE INTO attachments(id, target_kind, target_id, kind, author_peer, signature, payload_json, blobs_json, created_at) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![id, target_kind, target_id, kind, author_peer, signature, payload_json, blobs_json, created_at],
    )?)
}

pub fn upsert_action_cache_tx(
    tx: &Transaction<'_>,
    key: &str,
    object_id: &str,
    bytes: i64,
    created_at: i64,
    last_used_at: i64,
) -> Result<()> {
    tx.execute(
        "INSERT INTO action_cache(key, object_id, bytes, created_at, last_used_at) VALUES(?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(key) DO UPDATE SET object_id = excluded.object_id, bytes = excluded.bytes,
           last_used_at = MAX(action_cache.last_used_at, excluded.last_used_at)",
        params![key, object_id, bytes, created_at, last_used_at],
    )?;
    Ok(())
}

const ACTION_CACHE_ACCOUNTING_DDL: &str = "
CREATE INDEX IF NOT EXISTS idx_action_cache_lru ON action_cache(last_used_at, created_at);
CREATE TABLE IF NOT EXISTS action_cache_meta (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    total_bytes INTEGER NOT NULL
);
CREATE TRIGGER IF NOT EXISTS trg_action_cache_ins AFTER INSERT ON action_cache BEGIN
    UPDATE action_cache_meta SET total_bytes = MAX(0, total_bytes + MAX(NEW.bytes, 0)) WHERE id = 1;
END;
CREATE TRIGGER IF NOT EXISTS trg_action_cache_upd AFTER UPDATE OF bytes ON action_cache BEGIN
    UPDATE action_cache_meta SET total_bytes = MAX(0, total_bytes - MAX(OLD.bytes, 0) + MAX(NEW.bytes, 0)) WHERE id = 1;
END;
CREATE TRIGGER IF NOT EXISTS trg_action_cache_del AFTER DELETE ON action_cache BEGIN
    UPDATE action_cache_meta SET total_bytes = MAX(0, total_bytes - MAX(OLD.bytes, 0)) WHERE id = 1;
END;
";

/// Typed error returned when an existing SQLite database uses a retired pre-v23 schema.
#[derive(Debug)]
pub struct LegacySchemaError(String);

impl fmt::Display for LegacySchemaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for LegacySchemaError {}

/// Typed error for databases created by a newer Layr schema (used by sweepers to skip without RW open).
#[derive(Debug)]
struct NewerSchemaError(String);
impl fmt::Display for NewerSchemaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for NewerSchemaError {}

fn sidecar_path_for(path: &Path, suffix: &str) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

fn has_nonempty_sidecar(path: &Path, suffix: &str) -> bool {
    sidecar_path_for(path, suffix).symlink_metadata().is_ok_and(|m| m.is_file() && m.len() > 0)
}

fn missing_sidecar(path: &Path, suffix: &str) -> bool {
    sidecar_path_for(path, suffix).symlink_metadata().is_err_and(|e| matches!(e.kind(), NotFound | NotADirectory))
}

fn check_no_rollback_journal(path: &Path) -> StdResult<(), Option<bool>> {
    if missing_sidecar(path, "-journal") { Ok(()) } else { Err(None) }
}

fn reject_newer_schema(path: &Path, sweep_what: Option<&str>, ver: i32) -> Result<()> {
    if let Some(what) = sweep_what
        && ver > CURRENT_SCHEMA_VERSION
    {
        if !what.is_empty() {
            eprintln!("warning: {what} skipped {}: written by a newer Layr", path.display());
        }
        return Err(NewerSchemaError(format!("{} uses newer schema v{ver}", path.display())).into());
    }
    Ok(())
}

#[cfg(unix)]
fn conn_has_moved(conn: &Connection) -> Result<bool> {
    let mut moved = 0;
    conn.file_control(DEFAULT_NAME, HasMoved(&mut moved)).context("check sqlite database movement")?;
    Ok(moved != 0)
}

#[cfg(not(unix))]
fn conn_has_moved(_: &Connection) -> Result<bool> {
    Ok(false)
}

fn schema_version(conn: &Connection) -> SqlResult<i32> {
    conn.pragma_query_value(None, "user_version", |r| r.get(0))
}

fn has_user_tables(conn: &Connection) -> SqlResult<bool> {
    conn.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%')", [], |r| {
        r.get(0)
    })
}

/// Require a valid UTF-8 path on every OS (Linux, macOS, Windows).
///
/// Layr forbids non-UTF-8 home, project, database, and workspace paths uniformly across platforms
/// instead of carrying OS-specific byte-path fallbacks:
/// - macOS APFS rejects non-UTF-8 filenames at the VFS layer (`EILSEQ`), and Windows paths cannot
///   hold arbitrary raw bytes (unpaired UTF-16 surrogates are invalid UTF-8).
/// - Layr stores paths as UTF-8 strings in SQLite (`lines.path`), Git trees, VFS layers, JSON/HTTP
///   APIs, and peer sync metadata; lossy conversion would corrupt paths or alias distinct raw-byte
///   directories (e.g. `proj_\xff` vs `proj_\u{FFFD}`) onto the same SQLite `file:` URI.
/// - One uniform UTF-8 rule keeps the path model simple so Linux, macOS, and Windows peers can
///   collaborate on the same project over a network without OS-only edge cases.
pub(crate) fn require_utf8_path<'a>(path: &'a Path, what: &str) -> Result<&'a str> {
    path.to_str()
        .ok_or_else(|| anyhow!("{what} path '{}' is not valid UTF-8; Layr requires UTF-8 paths on all OSes", path.display()))
}

/// Verify both `path` and its deepest existing canonical ancestor (or `.` for unresolved relative
/// paths) are valid UTF-8 so a UTF-8 symlink or relative path cannot point into a non-UTF-8 dir.
fn utf8_db(path: &Path) -> Result<&str> {
    let s = require_utf8_path(path, "database")?;
    if let Some(real) = path.ancestors().find_map(|a| canonicalize(a).ok()).or_else(|| canonicalize(".").ok()) {
        require_utf8_path(&real, "database")?;
    }
    Ok(s)
}

/// Build a read-only SQLite `file:` URI for a UTF-8 database path (identical across all OSes).
/// Rejects non-UTF-8 paths via [`require_utf8_path`] instead of OS-specific raw-byte escaping or
/// lossy conversion, keeping the URI logic platform-independent and free of aliasing bugs.
fn ro_uri(path: &Path, mode: &str) -> Result<String> {
    let mut out = String::from("file:");
    for ch in utf8_db(path)?.chars() {
        if matches!(ch, '%' | '?' | '#' | '\0'..='\x1f' | '\x7f') {
            let _ = fmt::Write::write_fmt(&mut out, format_args!("%{:02X}", ch as u8));
        } else {
            out.push(ch);
        }
    }
    Ok(format!("{out}?mode=ro&{mode}"))
}

impl ProjectDb {
    pub fn is_legacy_schema_err(err: &Error) -> bool {
        err.downcast_ref::<LegacySchemaError>().is_some()
    }

    pub fn is_newer_schema_err(err: &Error) -> bool {
        err.downcast_ref::<NewerSchemaError>().is_some()
    }

    pub(crate) fn legacy_schema_err(path: &Path, ver: i32) -> Error {
        let tail = if path.file_name().and_then(|s| s.to_str()) == Some("meta.sqlite")
            && let Some(pdir) = path.parent()
        {
            if !crate::Repo::has_valid_common_git_dir(pdir) {
                " and legacy per-line .git mirrors; migrate once with layr v2.23.0: `layr sys update --version v2.23.0 --target /tmp/layr-2.23.0 && /tmp/layr-2.23.0 sys migrate-git --apply && rm /tmp/layr-2.23.0`"
            } else {
                "; open this project once with layr v2.23.0 (`layr sys update --version v2.23.0 --target /tmp/layr-2.23.0 && /tmp/layr-2.23.0 status && rm /tmp/layr-2.23.0`) before upgrading"
            }
        } else {
            "; run layr v2.23.0 once (`layr sys update --version v2.23.0 --target /tmp/layr-2.23.0 && /tmp/layr-2.23.0 sys doctor && rm /tmp/layr-2.23.0`) to migrate before upgrading"
        };
        LegacySchemaError(format!(
            "database {} uses legacy schema version {ver} (< {CURRENT_SCHEMA_VERSION}){tail}",
            path.display(),
        ))
        .into()
    }

    /// Inspect `PRAGMA user_version` without opening read-write or creating/checkpointing WAL sidecars.
    pub fn open_probe_schema_version(path: &Path) -> Option<i32> {
        schema_version(&Self::open_ro_wal_aware_inner(path, false).ok()?).ok()
    }

    /// Open an existing database strictly read-only without creating `-wal`/`-shm` sidecars when
    /// no non-empty WAL is present, and without checkpointing or mutating an existing WAL.
    pub(crate) fn open_ro_wal_aware(path: &Path) -> Result<Connection> {
        Self::open_ro_wal_aware_inner(path, true)
    }

    fn open_ro_wal_aware_inner(path: &Path, allow_recover: bool) -> Result<Connection> {
        utf8_db(path)?;
        let real = canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        if check_no_rollback_journal(&real).is_err() {
            bail!("cannot read {} while rollback journal is present", path.display());
        }
        if !has_nonempty_sidecar(&real, "-wal") {
            #[expect(clippy::disallowed_methods)]
            let mut conn = Connection::open_with_flags(ro_uri(&real, "immutable=1")?, RO_URI_FLAGS)
                .with_context(|| format!("open sqlite read-only {}", path.display()))?;
            configure_conn(&mut conn, BUSY_TIMEOUT, false)?;
            return Ok(conn);
        }
        #[expect(clippy::disallowed_methods)]
        if allow_recover
            && missing_sidecar(&real, "-shm")
            && Self::is_unrecovered_layr_wal(&real)
            && let Ok(mut conn) =
                Connection::open_with_flags(&real, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)
        {
            let _ = conn.set_db_config(SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true);
            configure_conn(&mut conn, BUSY_TIMEOUT, false)?;
            return Ok(conn);
        }
        Self::probe_connection(&real, false).with_context(|| format!("open sqlite read-only {}", path.display()))
    }

    /// True if `path` has a missing `-shm` alongside a nonempty WAL whose committed state matches
    /// Layr's 12-column schema. Never opens the original SQLite DB RW or raw-opens `path`.
    fn is_unrecovered_layr_wal(path: &Path) -> bool {
        matches!(Self::probe_uncheckpointed_wal_layr(path), Some((12, _)))
    }

    /// Validate a WAL-backed database with missing `-shm` by copying the main DB through SQLite's
    /// own `immutable=1` backup API (never raw-opening `path`, so process-wide POSIX `fcntl` locks
    /// on other connections stay intact) and streaming `-wal` into a private `0700` temp directory.
    fn probe_uncheckpointed_wal_layr(path: &Path) -> Option<(i64, i32)> {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let wal = sidecar_path_for(path, "-wal");
        if !symlink_metadata(path).is_ok_and(|m| m.is_file() && m.len() >= 16)
            || !symlink_metadata(&wal).is_ok_and(|m| m.is_file() && m.len() > 0)
        {
            return None;
        }
        #[expect(clippy::disallowed_methods)]
        let mut src = Connection::open_with_flags(ro_uri(path, "immutable=1").ok()?, RO_URI_FLAGS).ok()?;
        configure_conn(&mut src, Duration::from_millis(50), false).ok()?;
        let tmp = temp_dir().join(format!("layr-wal-probe-{}-{}", id(), SEQ.fetch_add(1, Relaxed)));
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut db_dir = DirBuilder::new();
        #[cfg(unix)]
        db_dir.mode(0o700);
        db_dir.create(&tmp).ok()?;
        let new_0600 = |p: &Path| {
            let mut o = OpenOptions::new();
            o.create_new(true).write(true);
            #[cfg(unix)]
            o.mode(0o600);
            o.open(p)
        };
        let res = (|| {
            let dst = tmp.join("db.sqlite");
            drop(new_0600(&dst).ok()?);
            {
                #[expect(clippy::disallowed_methods)]
                let mut dc = Connection::open_with_flags(&dst, RW_EXISTING_FLAGS).ok()?;
                attach_cost_trace(&mut dc);
                Backup::new(&src, &mut dc).ok()?.run_to_completion(256, Duration::ZERO, None).ok()?;
            }
            drop(src);
            {
                let mut f = OpenOptions::new().write(true).open(&dst).ok()?;
                if f.metadata().ok()?.len() >= 100 {
                    f.seek(Start(18)).ok()?;
                    f.write_all(&[2, 2]).ok()?;
                }
            }
            copy(&mut File::open(&wal).ok()?, &mut new_0600(&sidecar_path_for(&dst, "-wal")).ok()?).ok()?;
            #[expect(clippy::disallowed_methods)]
            let mut conn = Connection::open_with_flags(&dst, RW_EXISTING_FLAGS).ok()?;
            configure_conn(&mut conn, Duration::from_millis(50), false).ok()?;
            Self::layr_schema_info(&conn).ok().map(|(c, v, _)| (c, v))
        })();
        let _ = remove_dir_all(&tmp);
        res
    }

    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        // Reject non-UTF-8 database paths before creating directories (see `require_utf8_path`).
        utf8_db(&path)?;
        if path.is_file() {
            return Self::open_existing(&path);
        }
        ensure_parent_dir(&path)?;
        let db = Self::with_path(path);
        db.init_schema()?;
        Ok(db)
    }

    /// Read-only probe of whether `path` is a Layr project SQLite database (never writes,
    /// creates, migrates, or spawns `-wal`/`-shm` on unrelated app databases).
    /// Returns `Some(true)` for a Layr DB (all 12 core columns across `layers`/`lines`/`commits`),
    /// `Some(false)` for a readable non-Layr file/DB, or `None` on I/O, permission, busy, or lock
    /// errors so fail-closed callers (GC, cleanup) halt instead of dropping live projects.
    pub fn probe_layr_project_db(path: &Path) -> Option<bool> {
        match Self::open_layr_probe(path) {
            Ok(_) => Some(true),
            Err(verdict) => verdict,
        }
    }

    fn layr_schema_info(conn: &Connection) -> SqlResult<(i64, i32, i32)> {
        conn.query_row(
            "SELECT \
             (SELECT COUNT(*) FROM pragma_table_info('layers') WHERE name IN ('name','visibility','wrapped_keys_json','paths_json')) \
             + (SELECT COUNT(*) FROM pragma_table_info('lines') WHERE name IN ('name','path','layer_heads_json','change_id')) \
             + (SELECT COUNT(*) FROM pragma_table_info('commits') WHERE name IN ('oid','layer','tree_id','message_blob')), \
             (SELECT user_version FROM pragma_user_version), \
             (SELECT schema_version FROM pragma_schema_version)",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
    }

    fn check_project_file(path: &Path) -> StdResult<(), Option<bool>> {
        match symlink_metadata(path) {
            Ok(m) if m.is_file() && m.len() >= 16 => Ok(()),
            Ok(_) => Err(Some(false)),
            Err(e) if matches!(e.kind(), NotFound | NotADirectory) => Err(Some(false)),
            Err(_) => Err(None),
        }
    }

    fn open_layr_probe_with(path: &Path, timeout: Duration) -> StdResult<(Connection, i32, i32), (Option<bool>, bool)> {
        // Non-UTF-8 paths are forbidden on every OS (see `require_utf8_path`); fail closed (`None`)
        // so GC pauses instead of treating an uninspectable project directory as non-Layr.
        utf8_db(path).map_err(|_| (None, false))?;
        check_no_rollback_journal(path).map_err(|v| (v, false))?;
        Self::check_project_file(path).map_err(|v| (v, false))?;
        let deadline = Instant::now() + timeout;
        let inspect = |conn: &mut Connection| -> SqlResult<(i64, i32, i32)> {
            set_busy_deadline(conn, deadline)?;
            Self::layr_schema_info(conn)
        };
        let is_cantopen = |e: &rusqlite::Error| e.sqlite_error_code() == Some(ErrorCode::CannotOpen);
        // Open through SQLite directly without a raw `fs::File::open` on valid databases so we
        // never release process-wide POSIX `fcntl` locks held by another SQLite connection.
        // If `readonly_shm=1` hits `CannotOpen` on a 0-byte WAL, read `immutable=1` and then run a
        // post-check lock probe so any concurrent exclusive lock held across the read fails closed.
        let wal_empty = || sidecar_path_for(path, "-wal").symlink_metadata().is_ok_and(|m| m.is_file() && m.len() == 0);
        let mut conn = Self::probe_connection(path, false).ok_or((None, false))?;
        let mut checked = inspect(&mut conn);
        if checked.as_ref().is_err_and(is_cantopen) && wal_empty() {
            let mut imm = Self::probe_connection(path, true).ok_or((None, false))?;
            checked = inspect(&mut imm);
            if checked.is_ok() {
                // Reuse the already-open `readonly_shm=1` handle for the post-check lock probe
                // instead of opening a third connection (keeps DbOpens within cost contracts).
                let post = inspect(&mut conn);
                let unlocked = wal_empty() && (post.is_ok() || post.as_ref().is_err_and(is_cantopen));
                if !unlocked {
                    return Err((None, false));
                }
                conn = imm;
            }
        }
        match checked {
            Ok((12, ver, sver)) => {
                // Restore standard BUSY_TIMEOUT before handing the connection to callers.
                let _ = conn.busy_timeout(BUSY_TIMEOUT);
                Ok((conn, ver, sver))
            }
            Ok((_, ver, _)) if ver > CURRENT_SCHEMA_VERSION => Err((None, false)),
            Ok(_) => Err((Some(false), false)),
            Err(e) if e.sqlite_error_code() == Some(ErrorCode::NotADatabase) => {
                drop(conn);
                let mut hdr = [0u8; 16];
                match File::open(path).and_then(|mut f| f.read_exact(&mut hdr)) {
                    Ok(()) if &hdr == b"SQLite format 3\0" => Err((None, false)),
                    Ok(()) => Err((Some(false), false)),
                    Err(ioe) if ioe.kind() == UnexpectedEof => Err((Some(false), false)),
                    Err(_) => Err((None, false)),
                }
            }
            Err(e) => Err((None, is_cantopen(&e))),
        }
    }

    pub(crate) fn open_layr_probe_versioned(path: &Path) -> StdResult<(Connection, i32), Option<bool>> {
        Self::open_layr_probe_with(path, BUSY_TIMEOUT).map(|(c, v, _)| (c, v)).map_err(|(v, _)| v)
    }

    /// [`Self::probe_layr_project_db`] that keeps the read-only probe connection of a Layr
    /// project DB, so a caller that reads next needs no second open. `Err` carries the verdict.
    pub fn open_layr_probe(path: &Path) -> StdResult<Connection, Option<bool>> {
        Self::open_layr_probe_with(path, BUSY_TIMEOUT).map(|(c, _, _)| c).map_err(|(v, _)| v)
    }

    /// Short read-only inspection of meta.sqlite. Never initialize or migrate a project.
    pub fn open_probe(path: &Path) -> Option<Connection> {
        check_no_rollback_journal(path).ok()?;
        Self::probe_connection(path, false)
    }

    fn probe_connection(path: &Path, after_cantopen: bool) -> Option<Connection> {
        // Discovery and dry runs must leave no `-shm` files. Only after SQLite has checked the
        // lock and failed to open `-shm` may we read a checkpointed DB with an empty WAL directly.
        let mode = match sidecar_path_for(path, "-wal").symlink_metadata() {
            Err(e) if e.kind() == NotFound => "immutable=1",
            Ok(m) if after_cantopen && m.is_file() && m.len() == 0 => "immutable=1",
            _ => "readonly_shm=1",
        };
        // Once the 16-byte SQLite header matched, ANY open/query error (including NotADatabase on
        // corrupted header bytes like byte 21, DatabaseCorrupt, Busy, or Locked) fails closed (`None`).
        #[expect(clippy::disallowed_methods)]
        let mut conn = Connection::open_with_flags(ro_uri(path, mode).ok()?, RO_URI_FLAGS).ok()?;
        configure_conn(&mut conn, Duration::from_millis(50), false).ok()?;
        Some(conn)
    }

    pub fn is_layr_project_db(path: &Path) -> bool {
        Self::probe_layr_project_db(path) == Some(true)
    }

    /// Validate that `path` is a supported Layr project DB through a non-mutating read-only probe
    /// before opening read-write. Rejects symlinks, foreign DBs, hot rollback journals, legacy
    /// schemas, and (when `sweep_what` is `Some`) newer schemas without creating sidecars or
    /// checkpointing WALs. For explicit user opens (`sweep_what.is_none()`) on a verified Layr DB
    /// whose `-shm` sidecar is missing alongside a nonempty WAL, recovers via RW open.
    pub fn open_existing_project(
        path: &Path,
        sweep_what: Option<&str>,
        probe_err: impl Fn(Option<bool>) -> Error,
    ) -> Result<Self> {
        utf8_db(path)?;
        let deadline = Instant::now() + BUSY_TIMEOUT;
        let rem = || deadline.saturating_duration_since(Instant::now());
        for attempt in 0..5 {
            let probe_ids = db_ids(path);
            match Self::open_layr_probe_with(path, rem()) {
                Ok((probe, ver, sver)) => {
                    drop(probe);
                    if ver < CURRENT_SCHEMA_VERSION {
                        return Err(Self::legacy_schema_err(path, ver));
                    }
                    reject_newer_schema(path, sweep_what, ver)?;
                    let verified = probe_ids.0.filter(|_| db_ids(path) == probe_ids).map(|id| (id, sver));
                    return Self::open_existing_inner(path, sweep_what, Some(&probe_err), verified, rem());
                }
                Err((None, cantopen)) if cantopen && check_no_rollback_journal(path).is_ok() => {
                    if rem().is_zero() {
                        return Err(probe_err(None));
                    }
                    if sweep_what.is_none() && has_nonempty_sidecar(path, "-wal") && missing_sidecar(path, "-shm") {
                        return match Self::probe_uncheckpointed_wal_layr(path) {
                            Some((12, v)) if v < CURRENT_SCHEMA_VERSION => Err(Self::legacy_schema_err(path, v)),
                            Some((12, _)) => {
                                let left = rem();
                                if left.is_zero() {
                                    return Err(probe_err(None));
                                }
                                Self::open_existing_inner(path, None, Some(&probe_err), None, left)
                            }
                            _ => Err(probe_err(None)),
                        };
                    }
                    if attempt < 4 && (missing_sidecar(path, "-wal") || !missing_sidecar(path, "-shm")) {
                        continue;
                    }
                    return Err(probe_err(None));
                }
                Err((v, _)) => return Err(probe_err(v)),
            }
        }
        Err(probe_err(None))
    }

    /// Open an already-existing SQLite database without `SQLITE_OPEN_CREATE` so concurrent
    /// clone-abort cleanup cannot be raced by an opener recreating `meta.sqlite`.
    /// Disables close-time WAL checkpointing before reading `user_version` so rejected legacy
    /// databases (including those with an uncheckpointed WAL) are never mutated or checkpointed.
    pub fn open_existing(path: impl AsRef<Path>) -> Result<Self> {
        Self::open_existing_inner(path.as_ref(), None, None, None, BUSY_TIMEOUT)
    }

    fn open_existing_inner(
        path: &Path,
        sweep_what: Option<&str>,
        probe_err: Option<&dyn Fn(Option<bool>) -> Error>,
        verified: Option<((u64, u64), i32)>,
        timeout: Duration,
    ) -> Result<Self> {
        utf8_db(path)?;
        if let Some(err) = probe_err {
            check_no_rollback_journal(path).map_err(err)?;
            Self::check_project_file(path).map_err(err)?;
        } else if metadata(path).is_ok_and(|m| m.len() > 0 && m.len() < 512) {
            bail!("corrupt or truncated sqlite database {}", path.display());
        }
        let real = canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let wal_existed = sidecar_path_for(&real, "-wal").symlink_metadata().is_ok();
        let before_ids = db_ids(path);
        #[expect(clippy::disallowed_methods)]
        let mut conn = Connection::open_with_flags(path, RW_EXISTING_FLAGS)
            .with_context(|| format!("open existing sqlite {}", path.display()))?;
        let _ = conn.set_db_config(SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true);
        let moved = conn_has_moved(&conn).unwrap_or(true);
        let file = (!moved && db_ids(path) == before_ids).then_some(before_ids.0).flatten();
        if moved || (before_ids.0.is_some() && file.is_none()) {
            bail!("sqlite database {} moved while opening", path.display());
        }
        attach_cost_trace(&mut conn);
        set_busy_deadline(&mut conn, Instant::now() + timeout)?;
        let same_inode = file.zip(verified).filter(|(f, (vid, _))| f == vid).map(|(_, (_, sver))| sver);
        let ctx = || format!("read schema version of {}", path.display());
        let ver = if let Some(err) = probe_err {
            if same_inode.is_some_and(|ps| conn.pragma_query_value(None, "schema_version", |r| r.get::<_, i32>(0)) == Ok(ps)) {
                schema_version(&conn).with_context(ctx)?
            } else {
                let (cols, v, _) = Self::layr_schema_info(&conn).with_context(ctx)?;
                if cols != 12 {
                    return Err(err(if v > CURRENT_SCHEMA_VERSION { None } else { Some(false) }));
                }
                v
            }
        } else {
            schema_version(&conn).with_context(ctx)?
        };
        reject_newer_schema(path, sweep_what, ver)?;
        let mut db = Self::with_path(path.to_path_buf());
        if sweep_what.is_some() {
            db.sweep_pin = Some((file, before_ids.1));
        }
        if ver < CURRENT_SCHEMA_VERSION {
            if probe_err.is_some()
                || ver > 0
                || has_user_tables(&conn).with_context(|| format!("read schema tables of {}", path.display()))?
            {
                if !wal_existed && !has_nonempty_sidecar(&real, "-wal") {
                    let _ = conn.set_db_config(SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, false);
                }
                return Err(Self::legacy_schema_err(path, ver));
            }
            let _ = conn.set_db_config(SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, false);
            drop(conn);
            db.init_schema()?;
        } else {
            conn.pragma_update(None, "synchronous", "NORMAL")?;
            conn.pragma_update(None, "foreign_keys", "ON")?;
            if sweep_what.is_none() {
                let _ = conn.set_db_config(SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, false);
            }
            conn.busy_timeout(BUSY_TIMEOUT)?;
            if let Some(file) = file {
                *db.lock_shared() = Some(SharedConn { conn, file });
            }
        }
        Ok(db)
    }

    fn with_path(path: PathBuf) -> Self {
        Self { path, shared: Arc::new(Mutex::new(None)), sweep_pin: None }
    }

    fn lock_shared(&self) -> MutexGuard<'_, Option<SharedConn>> {
        unpoison(self.shared.lock())
    }

    fn check_sweep_pin(&self, conn: Option<&Connection>) -> Result<()> {
        if let Some(pin) = self.sweep_pin
            && (db_ids(&self.path) != pin || conn.is_some_and(|c| conn_has_moved(c).unwrap_or(true)))
        {
            bail!("sqlite database {} moved while sweeping", self.path.display());
        }
        Ok(())
    }

    /// Run `f` on this handle's shared connection, taken out of the slot so no lock is held
    /// while `f` runs: nested and racing calls open their own connection instead of waiting,
    /// and a panic drops it (rolling back its transaction) without poisoning the lock. It goes
    /// back only with no transaction open, so the next call never reads an old snapshot.
    fn with_conn<T>(&self, f: impl FnOnce(&mut Connection) -> Result<T>) -> Result<T> {
        self.check_sweep_pin(None)?;
        let taken = self.lock_shared().take();
        let before = file_identity(&self.path);
        let mut shared = match taken.filter(|s| before == Some(s.file)) {
            Some(shared) => {
                self.check_sweep_pin(Some(&shared.conn))?;
                shared
            }
            None if self.sweep_pin.is_some() => {
                #[expect(clippy::disallowed_methods)]
                let mut conn = Connection::open_with_flags(&self.path, RW_EXISTING_FLAGS)
                    .with_context(|| format!("open sqlite {}", self.path.display()))?;
                let _ = conn.set_db_config(SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true);
                self.check_sweep_pin(Some(&conn))?;
                configure_conn(&mut conn, BUSY_TIMEOUT, true)?;
                match before {
                    Some(file) if file_identity(&self.path) == Some(file) => SharedConn { conn, file },
                    _ if !cfg!(unix) => return f(&mut conn),
                    _ => bail!("sqlite database {} moved while sweeping", self.path.display()),
                }
            }
            // Keep a new connection only if no replace of the file raced its open.
            None => match (self.connect()?, before) {
                (conn, Some(file)) if file_identity(&self.path) == Some(file) => SharedConn { conn, file },
                (conn, _) => return f(&mut { conn }),
            },
        };
        let out = f(&mut shared.conn);
        let mut slot = self.lock_shared();
        if shared.conn.is_autocommit() && slot.is_none() {
            *slot = Some(shared);
        }
        out
    }

    /// True when the database was written by a newer Layr (higher `user_version`). Sweepers must
    /// then stop: the newer schema may hold roots this binary does not know.
    pub fn schema_is_newer_than_binary(&self) -> Result<bool> {
        Ok(self.read(|conn| Ok(schema_version(conn)?))? > CURRENT_SCHEMA_VERSION)
    }

    /// For sweepers scoped to one project: refuse before any row or folder changes.
    pub fn ensure_schema_not_newer(&self, what: &str) -> Result<()> {
        if self.schema_is_newer_than_binary()? {
            bail!("{} was written by a newer Layr; upgrade Layr before running {what}", self.path.display());
        }
        Ok(())
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn prune_cache_entries_keep(&self, keep_entries: usize) -> Result<usize> {
        if keep_entries == 0 {
            return Ok(0);
        }
        let sql =
            format!("DELETE FROM cache_entries WHERE rowid IN (SELECT rowid FROM ({CACHE_BUCKET_RANK_FROM}) WHERE rn > ?1)");
        self.write(|tx| Ok(tx.execute(&sql, params![keep_entries as i64])?))
    }

    pub fn prune_action_cache_to_bytes(&self, max_bytes: u64) -> Result<usize> {
        self.prune_action_cache_to_bytes_keeping(max_bytes, max_bytes, &[])
    }

    fn action_cache_total_conn(conn: &Connection) -> StdResult<u64, rusqlite::Error> {
        conn.query_row("SELECT total_bytes FROM action_cache_meta WHERE id = 1", [], |r| r.get::<_, i64>(0))
            .map(|v| v.max(0) as u64)
    }

    fn ensure_action_cache_accounting_tx(tx: &Transaction<'_>) -> Result<u64> {
        if let Ok(total) = Self::action_cache_total_conn(tx) {
            return Ok(total);
        }
        tx.execute_batch(ACTION_CACHE_ACCOUNTING_DDL)?;
        let sum: i64 = tx.query_row("SELECT COALESCE(SUM(MAX(bytes, 0)), 0) FROM action_cache", [], |r| r.get(0))?;
        tx.execute("INSERT OR IGNORE INTO action_cache_meta(id, total_bytes) VALUES (1, ?1)", [sum])?;
        Ok(Self::action_cache_total_conn(tx)?)
    }

    pub fn prune_action_cache_to_bytes_keeping(&self, trigger_bytes: u64, target_bytes: u64, keep: &[&str]) -> Result<usize> {
        // O(1) read fast path: skip full-table scans on every store, and never touch newer schemas.
        let (ver, total_opt) = self.read(|c| {
            let ver = schema_version(c)?;
            let total = (ver <= CURRENT_SCHEMA_VERSION).then(|| Self::action_cache_total_conn(c).ok()).flatten();
            Ok((ver, total))
        })?;
        if ver > CURRENT_SCHEMA_VERSION || total_opt.is_some_and(|total| total <= trigger_bytes) {
            return Ok(0);
        }
        self.write(|tx| {
            if schema_version(tx)? > CURRENT_SCHEMA_VERSION {
                return Ok(0);
            }
            let mut total = Self::ensure_action_cache_accounting_tx(tx)?;
            if total <= trigger_bytes {
                return Ok(0);
            }
            let mut deleted = 0usize;
            let mut cursor: (i64, i64, i64) = (i64::MIN, i64::MIN, i64::MIN);
            let mut select_stmt = tx.prepare(
                "SELECT key, bytes, last_used_at, created_at, rowid FROM action_cache
                 WHERE (last_used_at, created_at, rowid) > (?1, ?2, ?3)
                 ORDER BY last_used_at ASC, created_at ASC, rowid ASC LIMIT 256",
            )?;
            let mut del_stmt = tx.prepare("DELETE FROM action_cache WHERE key = ?1")?;
            while total > target_bytes {
                let batch: Vec<(String, u64, i64, i64, i64)> = select_stmt
                    .query_map(params![cursor.0, cursor.1, cursor.2], |r| {
                        Ok((r.get(0)?, r.get::<_, i64>(1)?.max(0) as u64, r.get(2)?, r.get(3)?, r.get(4)?))
                    })?
                    .collect::<StdResult<_, _>>()?;
                if batch.is_empty() {
                    break;
                }
                for (key, bytes, lu, ca, rid) in batch {
                    cursor = (lu, ca, rid);
                    if total <= target_bytes {
                        break;
                    }
                    if keep.contains(&key.as_str()) {
                        continue;
                    }
                    deleted += del_stmt.execute(params![key])?;
                    total = total.saturating_sub(bytes);
                }
            }
            Ok(deleted)
        })
    }

    pub fn prune_oldest_cache_entry_keeping_one(&self) -> Result<bool> {
        let sql = format!(
            "SELECT rowid FROM ({CACHE_BUCKET_RANK_FROM}) WHERE rn > 1 ORDER BY last_used_at ASC, created_at ASC, rowid ASC LIMIT 1"
        );
        self.write(|tx| {
            let Some(rowid): Option<i64> = tx.query_row(&sql, [], |r| r.get(0)).ok() else {
                return Ok(false);
            };
            Ok(tx.execute("DELETE FROM cache_entries WHERE rowid = ?1", params![rowid])? > 0)
        })
    }

    /// Delete all `cache_entries` rows (or only rows matching `cache_name`) for this project.
    pub fn prune_cache_entries(&self, cache_name: Option<&str>) -> Result<usize> {
        self.write(|tx| {
            let n = match cache_name {
                Some(name) => tx.execute("DELETE FROM cache_entries WHERE cache_name = ?1", params![name])?,
                None => tx.execute("DELETE FROM cache_entries", [])?,
            };
            Ok(n)
        })
    }

    /// Return `(cache_name, format, toolchain, entry_count, total_bytes)` groups for admin/status inspection.
    pub fn cache_entries_summary_conn(conn: &Connection) -> Result<Vec<(String, String, String, usize, u64)>> {
        let mut stmt = conn.prepare(
            "SELECT cache_name, format, toolchain, COUNT(*), COALESCE(SUM(bytes), 0)
             FROM cache_entries
             GROUP BY cache_name, format, toolchain
             ORDER BY cache_name ASC, format ASC, toolchain ASC",
        )?;
        stmt.query_map([], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get::<_, i64>(3)?.max(0) as usize, r.get::<_, i64>(4)?.max(0) as u64))
        })?
        .map(|r| r.map_err(Into::into))
        .collect()
    }

    pub fn cache_entries_summary(&self) -> Result<Vec<(String, String, String, usize, u64)>> {
        self.read(Self::cache_entries_summary_conn)
    }

    /// Total recorded cache bytes (`cache_entries` + `action_cache`) on an open project connection.
    pub fn total_cache_bytes_conn(conn: &Connection) -> Result<u64> {
        let c: i64 = conn.query_row("SELECT COALESCE(SUM(bytes), 0) FROM cache_entries", [], |r| r.get(0))?;
        let a: i64 = conn.query_row("SELECT COALESCE(SUM(bytes), 0) FROM action_cache", [], |r| r.get(0))?;
        Ok(c.max(0) as u64 + a.max(0) as u64)
    }

    /// True when the project's `main` line has `mount_kind = 'lazy'`.
    pub fn is_lazy_main_conn(conn: &Connection) -> Result<bool> {
        Ok(conn
            .query_row("SELECT mount_kind = 'lazy' FROM lines WHERE name = 'main'", [], |r| r.get(0))
            .optional()?
            .unwrap_or(false))
    }

    /// Total recorded cache bytes (`cache_entries` + `action_cache`) for this project.
    pub fn total_cache_bytes(&self) -> Result<u64> {
        self.read(Self::total_cache_bytes_conn)
    }

    pub fn connect(&self) -> Result<Connection> {
        #[expect(clippy::disallowed_methods)]
        let mut conn = Connection::open(&self.path).with_context(|| format!("open sqlite {}", self.path.display()))?;
        configure_conn(&mut conn, BUSY_TIMEOUT, true)?;
        Ok(conn)
    }

    fn init_schema(&self) -> Result<()> {
        *self.lock_shared() = None;
        let (before, dir_before) = db_ids(&self.path);
        let mut conn = self.connect()?;
        let check_stable = |conn: &Connection| -> Result<Option<(u64, u64)>> {
            let (after, dir_after) = db_ids(&self.path);
            let ok = !conn_has_moved(conn)?
                && dir_after == dir_before
                && before.is_none_or(|b| after == Some(b))
                && (!cfg!(unix) || (after.is_some() && dir_before.is_some()));
            if !ok {
                bail!("sqlite database {} moved during initialization", self.path.display());
            }
            Ok(after)
        };
        let _ = check_stable(&conn)?;
        let mode: String = conn
            .pragma_update_and_check(None, "journal_mode", "WAL", |r| r.get(0))
            .with_context(|| format!("enable WAL journal_mode on {}", self.path.display()))?;
        if !mode.eq_ignore_ascii_case("wal") {
            bail!("failed to enable SQLite WAL journal_mode on {} (got '{mode}')", self.path.display());
        }
        let _ = check_stable(&conn)?;
        // Run schema creation directly on `conn` (never `self.write()`, which could open a
        // replacement database in DELETE mode if `self.path` moved mid-init).
        inc(Cost::SqlWriteTxns);
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let ver = schema_version(&tx)?;
        if ver < CURRENT_SCHEMA_VERSION {
            if ver > 0 || has_user_tables(&tx)? {
                return Err(Self::legacy_schema_err(&self.path, ver));
            }
            tx.execute_batch(SCHEMA)?;
            tx.execute_batch(ACTION_CACHE_ACCOUNTING_DDL)?;
            tx.execute("INSERT OR IGNORE INTO action_cache_meta(id, total_bytes) VALUES (1, 0)", [])?;
            tx.execute_batch(STAT_CACHE_DDL)?;
            tx.pragma_update(None, "user_version", CURRENT_SCHEMA_VERSION)?;
        }
        tx.commit()?;
        let _ = conn.execute_batch("PRAGMA wal_checkpoint(PASSIVE)");
        if let Some(file) = check_stable(&conn)? {
            *self.lock_shared() = Some(SharedConn { conn, file });
        }
        Ok(())
    }

    /// Execute a short read-only metadata query.
    pub fn read<T>(&self, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        self.with_conn(|conn| f(conn))
    }

    /// Run `f` inside one deferred read transaction, so every query sees the same snapshot.
    pub fn read_snapshot<T>(&self, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        self.with_conn(|conn| {
            let tx = conn.transaction()?;
            let out = f(&tx)?;
            tx.finish()?;
            Ok(out)
        })
    }

    /// Query a vector of mapped rows in one short read connection.
    pub fn query_vec<T, P: Params>(&self, sql: &str, params: P, map: impl FnMut(&Row<'_>) -> SqlResult<T>) -> Result<Vec<T>> {
        self.read(|conn| {
            let mut stmt = conn.prepare(sql)?;
            let rows = stmt.query_map(params, map)?;
            Ok(rows.collect::<SqlResult<Vec<_>>>()?)
        })
    }

    /// Query an optional single mapped row in one short read connection.
    pub fn query_opt<T, P: Params>(&self, sql: &str, params: P, map: impl FnOnce(&Row<'_>) -> SqlResult<T>) -> Result<Option<T>> {
        self.read(|conn| {
            let mut stmt = conn.prepare(sql)?;
            let mut rows = stmt.query(params)?;
            Ok(rows.next()?.map(map).transpose()?)
        })
    }

    /// Probe whether the database accepts write transactions without modifying any rows.
    /// Fails immediately with `SQLITE_READONLY` if the database file, WAL, or directory is read-only.
    pub fn ensure_writable(&self) -> Result<()> {
        self.with_conn(|conn| {
            if conn.is_readonly(MAIN_DB)? {
                return Err(rusqlite::Error::SqliteFailure(
                    ffi::Error::new(ffi::SQLITE_READONLY),
                    Some("attempt to write a readonly database".into()),
                )
                .into());
            }
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            tx.execute("DELETE FROM action_cache WHERE 0", [])?;
            tx.rollback()?;
            Ok(())
        })
    }

    /// Execute a short IMMEDIATE write transaction (millisecond-transaction invariant).
    pub fn write<T>(&self, f: impl FnOnce(&Transaction<'_>) -> Result<T>) -> Result<T> {
        self.write_inner(f, true)
    }

    /// Execute a write transaction for rebuildable cache rows without forcing an immediate
    /// `wal_checkpoint(PASSIVE)` (avoids extra fsyncs on read-path `stat_cache` updates).
    pub(crate) fn write_cache<T>(&self, f: impl FnOnce(&Transaction<'_>) -> Result<T>) -> Result<T> {
        self.write_inner(f, false)
    }

    fn write_inner<T>(&self, f: impl FnOnce(&Transaction<'_>) -> Result<T>, checkpoint: bool) -> Result<T> {
        inc(Cost::SqlWriteTxns);
        self.with_conn(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            if self.sweep_pin.is_some() {
                self.check_sweep_pin(Some(&tx))?;
                let ver = schema_version(&tx)?;
                if ver < CURRENT_SCHEMA_VERSION {
                    return Err(Self::legacy_schema_err(&self.path, ver));
                }
                reject_newer_schema(&self.path, Some(""), ver)?;
            }
            let out = f(&tx)?;
            tx.commit()?;
            // Closing the last connection used to fold the WAL into `meta.sqlite` after every
            // write. The shared connection stays open, so fold it here for authoritative writes:
            // then the main file alone holds every committed write once no reader pins the WAL.
            if checkpoint {
                let _ = conn.query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |_| Ok(()));
            }
            Ok(out)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A database from a newer Layr keeps its version: neither `open` nor a direct schema init
    /// stamps this binary's version over it.
    #[test]
    fn schema_init_never_downgrades_a_newer_version() {
        let dir = std::env::temp_dir().join(format!("layr-db-newer-{}", rand::random::<u64>()));
        let db = ProjectDb::open(dir.join("meta.sqlite")).unwrap();
        let ver = |db: &ProjectDb| db.read(|c| Ok(c.pragma_query_value(None, "user_version", |r| r.get::<_, i32>(0))?)).unwrap();
        db.write(|tx| {
            tx.pragma_update(None, "user_version", CURRENT_SCHEMA_VERSION + 1)?;
            Ok(())
        })
        .unwrap();
        db.init_schema().unwrap();
        assert_eq!(ver(&db), CURRENT_SCHEMA_VERSION + 1);
        let reopened = ProjectDb::open_existing(dir.join("meta.sqlite")).unwrap();
        assert_eq!(ver(&reopened), CURRENT_SCHEMA_VERSION + 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Archive and restore move a row between `lines` and `archived_lines` in one commit. Two
    /// reads in `read_snapshot` see the tables before or after that commit, never half of it.
    #[test]
    fn read_snapshot_never_sees_half_of_a_row_move() {
        let dir = std::env::temp_dir().join(format!("layr-db-snapshot-{}", rand::random::<u64>()));
        let db = ProjectDb::open(dir.join("meta.sqlite")).unwrap();
        db.write(|tx| {
            tx.execute_batch("CREATE TABLE a(n TEXT); CREATE TABLE b(n TEXT); INSERT INTO a VALUES('x');")?;
            Ok(())
        })
        .unwrap();
        let count =
            |c: &Connection, t: &str| -> Result<i64> { Ok(c.query_row(&format!("SELECT COUNT(*) FROM {t}"), [], |r| r.get(0))?) };
        let move_row = |from: &str, to: &str| {
            db.write(|tx| {
                tx.execute_batch(&format!("DELETE FROM {from}; INSERT INTO {to} VALUES('x');"))?;
                Ok(())
            })
            .unwrap()
        };
        let seen = db
            .read_snapshot(|c| {
                let a = count(c, "a")?;
                move_row("a", "b");
                Ok(a + count(c, "b")?)
            })
            .unwrap();
        assert_eq!(seen, 1, "the row must be seen exactly once");
        let seen = db
            .read(|c| {
                let b = count(c, "b")?;
                move_row("b", "a");
                Ok(b + count(c, "a")?)
            })
            .unwrap();
        assert_eq!(seen, 2, "control: two plain reads see the row twice");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn synced_cache_entry_prefers_newer_and_clean_on_tie_and_shares_prune_bucket() {
        let dir = std::env::temp_dir().join(format!("layr-db-sync-{}", rand::random::<u64>()));
        let db = ProjectDb::open(dir.join("meta.sqlite")).unwrap();
        let oid = |b: u8| layr_objects::ObjectId::hash_bytes(&[b]);
        let attach = |tc: &str, b: u8| WarmCacheAttach {
            cache_name: "cargo".into(),
            os: "linux".into(),
            arch: "x86_64".into(),
            toolchain: tc.into(),
            format: CACHE_FORMAT_TREE.into(),
            tree_id: oid(b),
            baseline_mtime: 100,
            bytes: 10,
        };
        let rows =
            || -> Vec<(String, String, i64, i64)> {
                db.query_vec(
                "SELECT toolchain, tree_id, created_at, last_used_at FROM cache_entries WHERE commit_oid='c1' ORDER BY toolchain",
                [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            ).unwrap()
            };
        // 1. Newer raw (200), then older raw (100) ignored, then equal-second v3 (200) ignored.
        db.write(|tx| {
            attach("rust", 1).apply_synced_tx(tx, "c1", 200, 200)?;
            attach("rust", 2).apply_synced_tx(tx, "c1", 100, 250)?;
            attach("v3/rust", 3).apply_synced_tx(tx, "c1", 200, 200)?;
            Ok(())
        })
        .unwrap();
        assert_eq!(rows(), vec![("rust".into(), oid(1).to_hex(), 200, 250)]);

        // 2. Strictly newer v3 (300) replaces raw (200); older raw (100) is ignored (no duplicate).
        db.write(|tx| {
            attach("v3/rust", 4).apply_synced_tx(tx, "c1", 300, 300)?;
            attach("rust", 5).apply_synced_tx(tx, "c1", 100, 100)?;
            Ok(())
        })
        .unwrap();
        assert_eq!(rows(), vec![("v3/rust".into(), oid(4).to_hex(), 300, 300)]);

        // 3. Equal-second clean raw (300) beats v3 (300) and deletes sibling.
        db.write(|tx| attach("rust", 6).apply_synced_tx(tx, "c1", 300, 300)).unwrap();
        assert_eq!(rows(), vec![("rust".into(), oid(6).to_hex(), 300, 300)]);

        // 4. Pre-seeded mixed-client duplicate rows (both raw and v3 at 200) are deduplicated even
        //    on an older incoming arrival (150), keeping c0 inside a 2-commit retention limit.
        db.write(|tx| {
            attach("rust", 9).record_tx(tx, "c0", 100, 100)?;
            attach("v3/rust", 10).record_tx(tx, "c1", 300, 200)?; // pre-existing mixed-client duplicate alongside raw@300
            attach("v3/rust", 11).apply_synced_tx(tx, "c1", 150, 350)?;
            Ok(())
        })
        .unwrap();
        assert_eq!(rows(), vec![("rust".into(), oid(6).to_hex(), 300, 350)]);
        assert_eq!(db.prune_cache_entries_keep(2).unwrap(), 0);

        // 5. Shared 2-commit retention bucket across raw and v3/ spellings.
        db.write(|tx| {
            attach("v3/rust", 7).apply_synced_tx(tx, "c2", 400, 400)?;
            attach("rust", 8).apply_synced_tx(tx, "c3", 500, 500)?;
            Ok(())
        })
        .unwrap();
        let evicted = db.prune_cache_entries_keep(2).unwrap();
        assert_eq!(evicted, 2);
        let kept: Vec<String> =
            db.query_vec("SELECT commit_oid FROM cache_entries ORDER BY commit_oid", [], |r| r.get(0)).unwrap();
        assert_eq!(kept, vec!["c2", "c3"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pre_v23_schema_fails_closed_with_upgrade_guidance() {
        for (ver, existing) in [(22, false), (22, true), (19, false), (0, true)] {
            let dir = std::env::temp_dir().join(format!("layr-db-legacy-{ver}-{existing}-{}", rand::random::<u64>()));
            std::fs::create_dir_all(&dir).unwrap();
            let path = dir.join("meta.sqlite");
            {
                let conn = Connection::open(&path).unwrap();
                conn.execute_batch(&format!("CREATE TABLE layers(name TEXT PRIMARY KEY); PRAGMA user_version = {ver};")).unwrap();
            }
            let err = if existing { ProjectDb::open_existing(&path) } else { ProjectDb::open(&path) }
                .expect_err("pre-v23 schema must fail closed");
            let msg = format!("{err:#}");
            assert!(msg.contains("legacy schema version") && msg.contains("v2.23.0") && !msg.contains("v2.23.x"), "{msg}");
            assert!(ProjectDb::is_legacy_schema_err(&err), "must be typed LegacySchemaError");
            assert!(
                !dir.join("meta.sqlite-wal").exists() && !dir.join("meta.sqlite-shm").exists(),
                "clean legacy rejection must not create WAL/SHM sidecars"
            );
            let got: i32 = Connection::open(&path).unwrap().pragma_query_value(None, "user_version", |r| r.get(0)).unwrap();
            assert_eq!(got, ver, "failed open must not mutate user_version");
            let _ = std::fs::remove_dir_all(&dir);
        }
        // Truncated 64-byte header claiming v23 must be rejected.
        let tdir = std::env::temp_dir().join(format!("layr-db-trunc-{}", rand::random::<u64>()));
        std::fs::create_dir_all(&tdir).unwrap();
        let mut trunc = [0u8; 64];
        trunc[..16].copy_from_slice(b"SQLite format 3\0");
        trunc[60..64].copy_from_slice(&(CURRENT_SCHEMA_VERSION as u32).to_be_bytes());
        let tpath = tdir.join("meta.sqlite");
        std::fs::write(&tpath, trunc).unwrap();
        assert!(ProjectDb::open(&tpath).is_err(), "truncated v23 header must fail");
        let _ = std::fs::remove_dir_all(&tdir);
        // Clean WAL-mode v22 DB (with no -wal/-shm sidecars) must remain sidecar-free and untouched on rejection.
        let wdir = std::env::temp_dir().join(format!("layr-db-clean-wal-v22-{}", rand::random::<u64>()));
        std::fs::create_dir_all(&wdir).unwrap();
        let wpath = wdir.join("meta.sqlite");
        {
            let c = Connection::open(&wpath).unwrap();
            c.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE layers(name TEXT PRIMARY KEY); PRAGMA user_version=22;")
                .unwrap();
        }
        let w_before = std::fs::read(&wpath).unwrap();
        assert!(!wdir.join("meta.sqlite-wal").exists() && !wdir.join("meta.sqlite-shm").exists());
        assert!(ProjectDb::open(&wpath).is_err());
        assert!(ProjectDb::open_existing(&wpath).is_err());
        assert_eq!(std::fs::read(&wpath).unwrap(), w_before, "clean WAL v22 DB bytes changed");
        assert!(
            !wdir.join("meta.sqlite-wal").exists() && !wdir.join("meta.sqlite-shm").exists(),
            "clean WAL v22 rejection left sidecars"
        );
        let _ = std::fs::remove_dir_all(&wdir);
        // Main-file v23 + uncheckpointed WAL downgrading to v22 must be rejected without checkpointing.
        let ddir = std::env::temp_dir().join(format!("layr-db-wal-downgrade-{}", rand::random::<u64>()));
        std::fs::create_dir_all(&ddir).unwrap();
        let dpath = ddir.join("meta.sqlite");
        let dwal = ddir.join("meta.sqlite-wal");
        {
            let c = Connection::open(&dpath).unwrap();
            c.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE layers(name TEXT PRIMARY KEY); PRAGMA user_version=23; PRAGMA wal_checkpoint(TRUNCATE);").unwrap();
            let _r = Connection::open_with_flags(&dpath, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
            _r.execute_batch("BEGIN DEFERRED; SELECT COUNT(*) FROM layers;").unwrap();
            c.execute_batch("PRAGMA user_version=22;").unwrap();
            drop(c);
            let db_b = std::fs::read(&dpath).unwrap();
            let wal_b = std::fs::read(&dwal).unwrap();
            assert!(ProjectDb::open(&dpath).is_err(), "main-v23 + WAL-v22 must fail open()");
            assert!(ProjectDb::open_existing(&dpath).is_err(), "main-v23 + WAL-v22 must fail open_existing()");
            assert_eq!(std::fs::read(&dpath).unwrap(), db_b);
            assert_eq!(std::fs::read(&dwal).unwrap(), wal_b);
        }
        let _ = std::fs::remove_dir_all(&ddir);
        // Uncheckpointed WAL on a v22 DB must remain byte-for-byte untouched on rejection.
        let dir = std::env::temp_dir().join(format!("layr-db-legacy-wal-{}", rand::random::<u64>()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("meta.sqlite");
        let wal = dir.join("meta.sqlite-wal");
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;
                 CREATE TABLE layers(name TEXT PRIMARY KEY);
                 INSERT INTO layers(name) VALUES ('main');
                 PRAGMA user_version = 22;",
            )
            .unwrap();
            let _reader = Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
            _reader.execute_batch("BEGIN DEFERRED; SELECT COUNT(*) FROM layers;").unwrap();
            conn.execute("INSERT INTO layers(name) VALUES ('wal-only')", []).unwrap();
            drop(conn);
            // Copy/keep WAL intact while reader closes without checkpointing by closing reader after check:
            assert!(wal.is_file() && std::fs::metadata(&wal).unwrap().len() > 0, "expected non-empty WAL");
            let db_before = std::fs::read(&path).unwrap();
            let wal_before = std::fs::read(&wal).unwrap();
            assert!(ProjectDb::open(&path).is_err());
            assert!(ProjectDb::open_existing(&path).is_err());
            assert_eq!(std::fs::read(&path).unwrap(), db_before, "rejected open mutated main DB");
            assert_eq!(std::fs::read(&wal).unwrap(), wal_before, "rejected open checkpointed or mutated WAL");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn action_cache_accounting_is_o1_and_skips_newer_schema() {
        let dir = std::env::temp_dir().join(format!("layr-db-ac-{}", rand::random::<u64>()));
        let db = ProjectDb::open(dir.join("meta.sqlite")).unwrap();
        db.write(|tx| {
            tx.execute_batch(
                "INSERT INTO action_cache(key, object_id, bytes, created_at, last_used_at)
                 VALUES ('k1','a',100,1,1), ('k2','b',200,2,2), ('k3','c',300,3,3);",
            )?;
            Ok(())
        })
        .unwrap();
        let meta_total: i64 =
            db.read(|c| Ok(c.query_row("SELECT total_bytes FROM action_cache_meta WHERE id=1", [], |r| r.get(0))?)).unwrap();
        assert_eq!(meta_total, 600);
        // Newer schema must refuse automatic eviction completely.
        db.write(|tx| Ok(tx.pragma_update(None, "user_version", CURRENT_SCHEMA_VERSION + 100)?)).unwrap();
        assert_eq!(db.prune_action_cache_to_bytes_keeping(100, 100, &[]).unwrap(), 0);
        // Restore current version and verify bounded LRU eviction updates action_cache_meta.
        db.write(|tx| Ok(tx.pragma_update(None, "user_version", CURRENT_SCHEMA_VERSION)?)).unwrap();
        assert_eq!(db.prune_action_cache_to_bytes_keeping(350, 350, &["k3"]).unwrap(), 2);
        let after: i64 =
            db.read(|c| Ok(c.query_row("SELECT total_bytes FROM action_cache_meta WHERE id=1", [], |r| r.get(0))?)).unwrap();
        assert_eq!(after, 300);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cache_entries_admin_helpers() {
        let dir = std::env::temp_dir().join(format!("layr-db-fmt-{}", rand::random::<u64>()));
        let db = ProjectDb::open(dir.join("meta.sqlite")).unwrap();
        db.write(|tx| {
            tx.execute_batch(
                "INSERT INTO cache_entries(commit_oid, cache_name, os, arch, toolchain, tree_id, baseline_mtime, bytes, created_at, last_used_at, format)
                 VALUES ('c1','target-erofs','linux','aarch64','noop','aa',1,100,10,10,'erofs'),
                        ('c1','pgdata-ext4','linux','aarch64','noop','bb',1,200,10,10,'ext4'),
                        ('c1','target','linux','aarch64','tc1','cc',1,300,10,10,'tree');",
            )?;
            Ok(())
        }).unwrap();
        let summary = db.cache_entries_summary().unwrap();
        assert_eq!(
            summary,
            vec![
                ("pgdata-ext4".into(), "ext4".into(), "noop".into(), 1, 200),
                ("target".into(), "tree".into(), "tc1".into(), 1, 300),
                ("target-erofs".into(), "erofs".into(), "noop".into(), 1, 100),
            ]
        );
        assert_eq!(db.total_cache_bytes().unwrap(), 600);
        assert_eq!(db.prune_cache_entries(Some("pgdata-ext4")).unwrap(), 1);
        assert_eq!(db.total_cache_bytes().unwrap(), 400);
        assert_eq!(db.prune_cache_entries(None).unwrap(), 2);
        assert_eq!(db.total_cache_bytes().unwrap(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The shared connection must behave like a fresh connection per call: every call sees
    /// every commit made before it starts (no snapshot is carried between calls), nested and
    /// concurrent calls never wait on or lock each other, and a replaced file is reopened.
    #[test]
    fn shared_connection_never_serves_an_old_snapshot_or_locks() {
        let dir = std::env::temp_dir().join(format!("layr-db-shared-{}", rand::random::<u64>()));
        let path = dir.join("meta.sqlite");
        let a = ProjectDb::open(&path).unwrap();
        let other = ProjectDb::open_existing(&path).unwrap();
        let pin = |db: &ProjectDb, glob: String| {
            db.write(|tx| Ok(tx.execute("INSERT INTO layer_pins(layer, path_glob, pinned_at) VALUES('main', ?1, 0)", [glob])?))
                .unwrap();
        };
        let count = |db: &ProjectDb| -> i64 {
            db.read(|c| Ok(c.query_row("SELECT COUNT(*) FROM layer_pins", [], |r| r.get(0))?)).unwrap()
        };

        // 1. A commit by another connection is visible to the next call.
        pin(&a, "a0".into());
        assert_eq!(count(&a), 1);
        pin(&other, "b0".into());
        assert_eq!(count(&a), 2, "the shared connection served an old snapshot");

        // 2. Nested calls take a fresh connection instead of deadlocking on the shared one.
        let nested = a
            .read(|c| {
                let mut stmt = c.prepare("SELECT path_glob FROM layer_pins ORDER BY path_glob")?;
                let mut rows = stmt.query([])?;
                let _first = rows.next()?;
                pin(&a, "a1".into());
                Ok(count(&a))
            })
            .unwrap();
        assert_eq!(nested, 3);

        // 3. A transaction left open inside a call is never carried into the next call.
        a.read(|c| {
            c.execute_batch("BEGIN")?;
            Ok(c.query_row("SELECT COUNT(*) FROM layer_pins", [], |r| r.get::<_, i64>(0))?)
        })
        .unwrap();
        pin(&other, "b1".into());
        assert_eq!(count(&a), 4, "an open transaction leaked into the next call");
        pin(&a, "a2".into());

        // 4. Writers on clones of one handle and on other handles, with readers, never fail
        //    with "database is locked" and never lose a write.
        let threads: Vec<_> = (0..8)
            .map(|t| {
                let db = if t % 2 == 0 { a.clone() } else { ProjectDb::open_existing(&path).unwrap() };
                std::thread::spawn(move || {
                    for i in 0..40 {
                        db.write(|tx| {
                            Ok(tx.execute(
                                "INSERT INTO layer_pins(layer, path_glob, pinned_at) VALUES('main', ?1, 0)",
                                [format!("t{t}-{i}")],
                            )?)
                        })
                        .unwrap();
                        let seen: i64 = db
                            .read(|c| {
                                Ok(c.query_row(
                                    "SELECT COUNT(*) FROM layer_pins WHERE path_glob LIKE ?1",
                                    [format!("t{t}-%")],
                                    |r| r.get(0),
                                )?)
                            })
                            .unwrap();
                        assert_eq!(seen, i + 1, "a thread did not see its own committed write");
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        assert_eq!(count(&a), 5 + 8 * 40);

        // 5. With shared connections still open and no reader pinning the WAL, a copy of the
        //    main file alone holds every committed write, as when each call closed its connection.
        pin(&a, "after".into());
        let copy = dir.join("copy.sqlite");
        std::fs::copy(&path, &copy).unwrap();
        let copied: i64 =
            Connection::open(&copy).unwrap().query_row("SELECT COUNT(*) FROM layer_pins", [], |r| r.get(0)).unwrap();
        assert_eq!(copied, 6 + 8 * 40, "committed writes stayed only in the WAL");

        // 6. A removed and recreated database is reopened, not read through the old file.
        drop(other);
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(dir.join(format!("meta.sqlite{suffix}")));
        }
        let fresh = ProjectDb::open(&path).unwrap();
        pin(&fresh, "new".into());
        assert_eq!(count(&a), 1, "the shared connection kept reading the removed file");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A panic inside a call must not poison the shared slot or keep its open transaction:
    /// the next call sees new commits and the shared connection is reused again.
    #[test]
    fn panic_inside_a_call_keeps_connection_sharing() {
        let dir = std::env::temp_dir().join(format!("layr-db-panic-{}", rand::random::<u64>()));
        let path = dir.join("meta.sqlite");
        let a = ProjectDb::open(&path).unwrap();
        let other = ProjectDb::open_existing(&path).unwrap();
        let pin = |db: &ProjectDb, glob: &str| {
            db.write(|tx| Ok(tx.execute("INSERT INTO layer_pins(layer, path_glob, pinned_at) VALUES('main', ?1, 0)", [glob])?))
                .unwrap();
        };
        let count = |db: &ProjectDb| -> i64 {
            db.read(|c| Ok(c.query_row("SELECT COUNT(*) FROM layer_pins", [], |r| r.get(0))?)).unwrap()
        };
        pin(&a, "a0");
        assert_eq!(count(&a), 1);

        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = a.read(|c| -> Result<()> {
                c.execute_batch("BEGIN")?;
                let _: i64 = c.query_row("SELECT COUNT(*) FROM layer_pins", [], |r| r.get(0))?;
                panic!("panic inside a call with an open transaction");
            });
        }));
        assert!(panicked.is_err());
        assert!(!a.shared.is_poisoned(), "a panic inside a call poisoned the shared slot");

        pin(&other, "b0");
        assert_eq!(count(&a), 2, "the next call read through the panicked call's snapshot");
        // A connection-local TEMP table proves the following call reuses the same connection.
        a.read(|c| Ok(c.execute_batch("CREATE TEMP TABLE shared_marker(x)")?)).unwrap();
        let reused: i64 = a
            .read(|c| Ok(c.query_row("SELECT COUNT(*) FROM temp.sqlite_master WHERE name = 'shared_marker'", [], |r| r.get(0))?))
            .unwrap();
        assert_eq!(reused, 1, "the shared connection was not reused after a panic");
        drop((a, other));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn open_existing_project_validates_in_one_open_and_protects_non_layr_and_legacy_dbs() {
        let dir = std::env::temp_dir().join(format!("layr-db-openproj-{}", rand::random::<u64>()));
        std::fs::create_dir_all(&dir).unwrap();
        let probe_err = |v: Option<bool>| anyhow::anyhow!("verdict={v:?}");

        // 1. Healthy v23 project DB opens, validates, sets exact pragmas, and retains shared conn.
        cost::enable();
        let ok_path = dir.join("ok.sqlite");
        drop(ProjectDb::open(&ok_path).unwrap());
        let before = cost::snapshot().get(Cost::DbOpens);
        let db = ProjectDb::open_existing_project(&ok_path, None, probe_err).unwrap();
        assert!(db.lock_shared().is_some(), "open_existing_project must retain its validated connection");
        assert_eq!(cost::snapshot().get(Cost::DbOpens) - before, 2, "probe + retained RW open = exact 2 Cost::DbOpens");
        let (cnt, sync_mode, fk): (i64, i64, i64) = db
            .read(|c| {
                Ok((
                    c.query_row("SELECT COUNT(*) FROM layers", [], |r| r.get(0))?,
                    c.pragma_query_value(None, "synchronous", |r| r.get(0))?,
                    c.pragma_query_value(None, "foreign_keys", |r| r.get(0))?,
                ))
            })
            .unwrap();
        assert_eq!((cnt, sync_mode, fk), (0, 1, 1), "synchronous=NORMAL(1) and foreign_keys=ON(1)");
        drop(db);

        // 2. Non-SQLite text file >= 16 bytes returns Some(false) without creating WAL/SHM sidecars.
        let txt_path = dir.join("plain.sqlite");
        std::fs::write(&txt_path, b"this is definitely not a sqlite database file\n").unwrap();
        let txt_err = ProjectDb::open_existing_project(&txt_path, None, probe_err).unwrap_err();
        assert!(txt_err.to_string().contains("verdict=Some(false)"), "{txt_err:#}");
        assert!(!sidecar_path_for(&txt_path, "-wal").exists() && !dir.join("plain.sqlite-shm").exists());

        // 3. Corrupt SQLite header fails closed with verdict=None.
        let bad_path = dir.join("corrupt.sqlite");
        let mut corrupt = b"SQLite format 3\0".to_vec();
        corrupt.extend_from_slice(&[0xff; 64]);
        std::fs::write(&bad_path, &corrupt).unwrap();
        let bad_err = ProjectDb::open_existing_project(&bad_path, None, probe_err).unwrap_err();
        assert!(bad_err.to_string().contains("verdict=None"), "{bad_err:#}");

        // 4a. Non-Layr SQLite DB with nonempty WAL returns Some(false) without checkpointing WAL,
        //     and when -shm is missing fails closed (None) without creating -shm or mutating WAL.
        let foreign_path = dir.join("foreign.sqlite");
        {
            let c = Connection::open(&foreign_path).unwrap();
            c.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0; CREATE TABLE notes(x TEXT); INSERT INTO notes VALUES ('keep');").unwrap();
            let _ = c.set_db_config(SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true);
        }
        let foreign_wal_bytes = std::fs::read(sidecar_path_for(&foreign_path, "-wal")).unwrap();
        assert!(!foreign_wal_bytes.is_empty());
        let f_err = ProjectDb::open_existing_project(&foreign_path, None, probe_err).unwrap_err();
        assert!(f_err.to_string().contains("verdict=Some(false)"), "{f_err:#}");
        assert_eq!(
            std::fs::read(sidecar_path_for(&foreign_path, "-wal")).unwrap(),
            foreign_wal_bytes,
            "foreign WAL must not change"
        );

        let foreign_shm = dir.join("foreign.sqlite-shm");
        let _ = std::fs::remove_file(&foreign_shm);
        let f_noshm_err = ProjectDb::open_existing_project(&foreign_path, None, probe_err).unwrap_err();
        assert!(f_noshm_err.to_string().contains("verdict=None"), "{f_noshm_err:#}");
        assert_eq!(
            std::fs::read(sidecar_path_for(&foreign_path, "-wal")).unwrap(),
            foreign_wal_bytes,
            "foreign WAL must not change"
        );
        assert!(!foreign_shm.exists(), "rejected foreign DB must not create -shm sidecar");

        // 4b. Symlinked meta.sqlite pointing to foreign WAL DB is rejected without mutating target.
        #[cfg(unix)]
        {
            let sym_path = dir.join("sym.sqlite");
            std::os::unix::fs::symlink(&foreign_path, &sym_path).unwrap();
            let s_err = ProjectDb::open_existing_project(&sym_path, None, probe_err).unwrap_err();
            assert!(s_err.to_string().contains("verdict=Some(false)"), "{s_err:#}");
            assert_eq!(std::fs::read(sidecar_path_for(&foreign_path, "-wal")).unwrap(), foreign_wal_bytes);
            assert!(!foreign_shm.exists());
        }

        // 4c. Clean WAL foreign DB (zero sidecars) stays sidecar-free; real hot rollback journal fails closed untouched.
        let clean_wal = dir.join("clean_wal.sqlite");
        {
            let c = Connection::open(&clean_wal).unwrap();
            c.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE notes(x TEXT);").unwrap();
        }
        assert!(!sidecar_path_for(&clean_wal, "-wal").exists() && !dir.join("clean_wal.sqlite-shm").exists());
        let cw_err = ProjectDb::open_existing_project(&clean_wal, None, probe_err).unwrap_err();
        assert!(cw_err.to_string().contains("verdict=Some(false)"), "{cw_err:#}");
        assert!(!sidecar_path_for(&clean_wal, "-wal").exists() && !dir.join("clean_wal.sqlite-shm").exists());

        // Real SQLite hot rollback journal (spilled dirty pages mid-EXCLUSIVE transaction with valid journal magic).
        let hot_src = dir.join("hot_src.sqlite");
        let hot_path = dir.join("hot.sqlite");
        let jpath = sidecar_path_for(&hot_path, "-journal");
        {
            let c = Connection::open(&hot_src).unwrap();
            c.execute_batch(
                "PRAGMA journal_mode=DELETE; PRAGMA cache_size=1; CREATE TABLE notes(id INTEGER PRIMARY KEY, x TEXT);",
            )
            .unwrap();
            let big = "x".repeat(4000);
            for i in 0..8 {
                c.execute("INSERT INTO notes VALUES(?1, ?2)", params![i, &big]).unwrap();
            }
            c.execute_batch("BEGIN EXCLUSIVE;").unwrap();
            for i in 0..8 {
                c.execute("UPDATE notes SET x = ?1 WHERE id = ?2", params![format!("y{i}-{}", "z".repeat(4000)), i]).unwrap();
            }
            std::fs::copy(&hot_src, &hot_path).unwrap();
            std::fs::copy(sidecar_path_for(&hot_src, "-journal"), &jpath).unwrap();
            c.execute_batch("ROLLBACK;").unwrap();
        }
        let jbytes = std::fs::read(&jpath).unwrap();
        assert_eq!(
            &jbytes[..8],
            &[0xd9, 0xd5, 0x05, 0xf9, 0x20, 0xa1, 0x63, 0xd7],
            "expected genuine hot SQLite rollback journal"
        );
        let h_err = ProjectDb::open_existing_project(&hot_path, None, probe_err).unwrap_err();
        assert!(h_err.to_string().contains("verdict=None"), "{h_err:#}");
        assert_eq!(std::fs::read(&jpath).unwrap(), jbytes, "hot rollback journal must not be recovered or removed");

        // Zero-byte DB with existing rollback journal must also fail closed (None), not Some(false).
        let zero_jdb = dir.join("zero_j.sqlite");
        std::fs::write(&zero_jdb, b"").unwrap();
        std::fs::write(sidecar_path_for(&zero_jdb, "-journal"), &jbytes).unwrap();
        assert_eq!(ProjectDb::probe_layr_project_db(&zero_jdb), None);

        // 4d. Valid Layr project with real committed WAL and deleted -shm recovers on explicit open
        //     and open_ro_wal_aware, including when the schema itself was never checkpointed out of -wal,
        //     while non-mutating probe stays fail-closed (None) without creating -shm.
        let rec_path = dir.join("recover.sqlite");
        drop(ProjectDb::open(&rec_path).unwrap());
        {
            let c = Connection::open(&rec_path).unwrap();
            c.execute_batch(
                "PRAGMA wal_autocheckpoint=0; INSERT INTO layer_pins(layer, path_glob, pinned_at) VALUES('main', 'wal-only', 1);",
            )
            .unwrap();
            let _ = c.set_db_config(SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true);
        }
        let rec_shm = sidecar_path_for(&rec_path, "-shm");
        let _ = std::fs::remove_file(&rec_shm);
        assert!(has_nonempty_sidecar(&rec_path, "-wal") && !rec_shm.exists());
        assert_eq!(ProjectDb::probe_layr_project_db(&rec_path), None, "discovery probe must stay non-mutating");
        assert!(!rec_shm.exists(), "discovery probe must not create -shm");
        {
            let ro = ProjectDb::open_ro_wal_aware(&rec_path).unwrap();
            let seen: i64 =
                ro.query_row("SELECT COUNT(*) FROM layer_pins WHERE path_glob = 'wal-only'", [], |r| r.get(0)).unwrap();
            assert_eq!(seen, 1, "open_ro_wal_aware must read WAL commits when -shm was missing");
        }
        let _ = std::fs::remove_file(&rec_shm);
        let rec_db = ProjectDb::open_existing_project(&rec_path, None, probe_err).unwrap();
        let seen: i64 = rec_db
            .read(|c| Ok(c.query_row("SELECT COUNT(*) FROM layer_pins WHERE path_glob = 'wal-only'", [], |r| r.get(0))?))
            .unwrap();
        assert_eq!(seen, 1, "explicit open_existing_project must recover missing-SHM WAL");
        drop(rec_db);

        // Uncheckpointed schema only in -wal (main file has 0 user tables) with deleted -shm recovers too.
        let unckpt_path = dir.join("unckpt.sqlite");
        {
            let c = Connection::open(&unckpt_path).unwrap();
            c.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;").unwrap();
            c.execute_batch(SCHEMA).unwrap();
            c.execute_batch(
                "PRAGMA user_version = 23; INSERT INTO layer_pins(layer, path_glob, pinned_at) VALUES('main', 'wal-schema', 1);",
            )
            .unwrap();
            let _ = c.set_db_config(SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true);
        }
        let _ = std::fs::remove_file(sidecar_path_for(&unckpt_path, "-shm"));
        assert_eq!(ProjectDb::probe_uncheckpointed_wal_layr(&unckpt_path), Some((12, CURRENT_SCHEMA_VERSION)));
        let unckpt_db = ProjectDb::open_existing_project(&unckpt_path, None, probe_err).unwrap();
        let seen: i64 = unckpt_db
            .read(|c| Ok(c.query_row("SELECT COUNT(*) FROM layer_pins WHERE path_glob = 'wal-schema'", [], |r| r.get(0))?))
            .unwrap();
        assert_eq!(seen, 1, "uncheckpointed WAL-only schema must recover");
        drop(unckpt_db);

        // 4e. v24 DB with 1 OR all 12 columns renamed fails closed (None), never Some(false).
        let v24_ren = dir.join("v24_renamed.sqlite");
        drop(ProjectDb::open(&v24_ren).unwrap());
        {
            let c = Connection::open(&v24_ren).unwrap();
            c.execute_batch("ALTER TABLE commits RENAME COLUMN message_blob TO message_v24; PRAGMA user_version = 24;").unwrap();
        }
        assert_eq!(ProjectDb::probe_layr_project_db(&v24_ren), None, "v24 renamed column must fail closed");
        let v24_all = dir.join("v24_all_renamed.sqlite");
        {
            let c = Connection::open(&v24_all).unwrap();
            c.execute_batch("CREATE TABLE future_tbl(k TEXT PRIMARY KEY); PRAGMA user_version = 24;").unwrap();
        }
        assert_eq!(ProjectDb::probe_layr_project_db(&v24_all), None, "v24 with 0 recognized columns must fail closed");

        // 4f. Non-UTF-8 paths (\xff) are forbidden uniformly on every OS (runs on both Linux and
        //     macOS without creating raw-byte dirs), never alias valid UTF-8 siblings (\u{FFFD}),
        //     and valid UTF-8 paths containing SQLite URI metacharacters (`%`, `?`, `#`) still work.
        let special_dir = dir.join("proj_тест_%?#");
        let special_db = special_dir.join("meta.sqlite");
        drop(ProjectDb::open(&special_db).unwrap());
        assert_eq!(ProjectDb::probe_layr_project_db(&special_db), Some(true));
        assert!(ProjectDb::open_existing_project(&special_db, None, probe_err).is_ok());
        #[cfg(unix)]
        {
            use std::ffi::OsStr;
            use std::os::unix::ffi::OsStrExt;
            let raw_dir = dir.join(OsStr::from_bytes(b"proj_\xff"));
            let repl_dir = dir.join("proj_\u{FFFD}");
            std::fs::create_dir_all(&repl_dir).unwrap();
            let raw_db = raw_dir.join("meta.sqlite");
            let repl_db = repl_dir.join("meta.sqlite");
            std::fs::write(&repl_db, b"not a sqlite database at all\n").unwrap();
            assert!(ProjectDb::open(&raw_db).is_err(), "non-UTF-8 DB path must be rejected on all OSes");
            assert!(!raw_dir.exists(), "rejected non-UTF-8 open must not create directories");
            assert!(ProjectDb::open_existing(&raw_db).is_err());
            assert!(ProjectDb::open_existing_project(&raw_db, None, probe_err).is_err());
            assert!(ProjectDb::open_ro_wal_aware(&raw_db).is_err());
            assert_eq!(ProjectDb::probe_layr_project_db(&raw_db), None, "non-UTF-8 probe must fail closed");
            assert!(crate::Repo::init(&raw_dir, "demo").is_err(), "non-UTF-8 Layr home must be rejected");
            let utf8_repo = crate::Repo::init(dir.join("utf8-home"), "demo").unwrap();
            assert!(
                utf8_repo.line_new_with_options("bad-att", None, Some(&raw_dir), false).is_err(),
                "non-UTF-8 --attach path must be rejected"
            );
            // If the host filesystem permits creating a non-UTF-8 entry inside a workspace (e.g. Linux),
            // Layr still rejects it when unignored and ignores it when .gitignored (on APFS creation
            // itself already fails with EILSEQ).
            let main_dir = PathBuf::from(utf8_repo.get_line("main").unwrap().unwrap().path);
            let bad_ws_file = main_dir.join(OsStr::from_bytes(b"bad_\xff.txt"));
            if std::fs::write(&bad_ws_file, b"x").is_ok() {
                assert!(utf8_repo.status("main").is_err(), "unignored non-UTF-8 workspace entry must be rejected");
                std::fs::write(main_dir.join(".gitignore"), "bad_*\n").unwrap();
                assert!(utf8_repo.status("main").is_ok(), "ignored non-UTF-8 workspace entry must be skipped");
            }
            assert_eq!(ProjectDb::probe_layr_project_db(&repl_db), Some(false));
            assert!(ProjectDb::open_existing_project(&repl_db, None, probe_err).is_err());
        }

        // 4g. Same-inode concurrent v23->v22 downgrade or DDL change is rejected on RW open.
        let dg_path = dir.join("downgrade.sqlite");
        drop(ProjectDb::open(&dg_path).unwrap());
        let dg_id = file_identity(&dg_path).unwrap();
        let (_, _, dg_sver) = ProjectDb::open_layr_probe_with(&dg_path, BUSY_TIMEOUT).unwrap();
        {
            let c = Connection::open(&dg_path).unwrap();
            c.execute_batch("PRAGMA user_version = 22;").unwrap();
        }
        let dg_err =
            ProjectDb::open_existing_inner(&dg_path, None, Some(&probe_err), Some((dg_id, dg_sver)), BUSY_TIMEOUT).unwrap_err();
        assert!(ProjectDb::is_legacy_schema_err(&dg_err), "same-inode v23->v22 must fail: {dg_err:#}");

        // 5. Legacy Layr DB with uncheckpointed WAL returns LegacySchemaError without checkpointing WAL.
        let leg_path = dir.join("legacy.sqlite");
        drop(ProjectDb::open(&leg_path).unwrap());
        {
            let c = Connection::open(&leg_path).unwrap();
            c.execute_batch("PRAGMA wal_autocheckpoint=0; PRAGMA user_version = 20;").unwrap();
            let _ = c.set_db_config(SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true);
        }
        let leg_wal_len = std::fs::metadata(sidecar_path_for(&leg_path, "-wal")).unwrap().len();
        assert!(leg_wal_len > 0);
        let leg_err = ProjectDb::open_existing_project(&leg_path, None, probe_err).unwrap_err();
        assert!(ProjectDb::is_legacy_schema_err(&leg_err), "{leg_err:#}");
        assert_eq!(
            std::fs::metadata(sidecar_path_for(&leg_path, "-wal")).unwrap().len(),
            leg_wal_len,
            "legacy WAL must not be checkpointed"
        );

        // 6. Newer-schema v24 Layr DB skipped by sweepers without RW open or WAL checkpoint.
        let v24_path = dir.join("v24.sqlite");
        drop(ProjectDb::open(&v24_path).unwrap());
        {
            let c = Connection::open(&v24_path).unwrap();
            c.execute_batch("PRAGMA wal_autocheckpoint=0; PRAGMA user_version = 24;").unwrap();
            let _ = c.set_db_config(SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true);
        }
        let v24_wal = std::fs::read(sidecar_path_for(&v24_path, "-wal")).unwrap();
        assert!(!v24_wal.is_empty());
        let v24_err = ProjectDb::open_existing_project(&v24_path, Some("gc"), probe_err).unwrap_err();
        assert!(ProjectDb::is_newer_schema_err(&v24_err), "{v24_err:#}");
        assert_eq!(
            std::fs::read(sidecar_path_for(&v24_path, "-wal")).unwrap(),
            v24_wal,
            "v24 WAL must not be checkpointed by sweep"
        );

        // 7. `conn_has_moved` detects an unlinked backing file on Unix (guards init_schema & open_existing).
        #[cfg(unix)]
        {
            let mv_path = dir.join("moved.sqlite");
            let c = Connection::open(&mv_path).unwrap();
            assert!(!conn_has_moved(&c).unwrap());
            std::fs::remove_file(&mv_path).unwrap();
            assert!(conn_has_moved(&c).unwrap(), "unlinked sqlite file must report HasMoved");
        }

        // 8. Sweep handle rejects both post-validation parent-symlink replacement and concurrent
        //    in-place upgrade to v24 inside BEGIN IMMEDIATE (deleting 0 rows).
        {
            let live_dir = dir.join("sweep-live");
            let repl_dir = dir.join("sweep-v24");
            std::fs::create_dir_all(&live_dir).unwrap();
            std::fs::create_dir_all(&repl_dir).unwrap();
            let live_db = live_dir.join("meta.sqlite");
            let repl_db = repl_dir.join("meta.sqlite");
            for (p, ver) in [(&live_db, CURRENT_SCHEMA_VERSION), (&repl_db, CURRENT_SCHEMA_VERSION + 1)] {
                let d = ProjectDb::open(p).unwrap();
                d.write(|tx| {
                    tx.execute(
                        "INSERT INTO cache_entries(commit_oid, cache_name, os, arch, toolchain, tree_id, baseline_mtime, bytes, created_at, last_used_at, format)
                         VALUES ('c1','build','linux','x86_64','tc','aa',1,100,1,1,'tree')",
                        [],
                    )?;
                    tx.pragma_update(None, "user_version", ver)?;
                    Ok(())
                })
                .unwrap();
            }
            #[cfg(unix)]
            {
                let link_dir = dir.join("sweep-link");
                std::os::unix::fs::symlink(&live_dir, &link_dir).unwrap();
                let sweep = ProjectDb::open_existing_project(&link_dir.join("meta.sqlite"), Some("gc"), probe_err).unwrap();
                std::fs::remove_file(&link_dir).unwrap();
                std::os::unix::fs::symlink(&repl_dir, &link_dir).unwrap();
                assert!(sweep.prune_cache_entries(None).is_err(), "retargeted sweep symlink must fail");
                let repl_rows: i64 = Connection::open(&repl_db)
                    .unwrap()
                    .query_row("SELECT COUNT(*) FROM cache_entries", [], |r| r.get(0))
                    .unwrap();
                assert_eq!(repl_rows, 1, "replacement v24 DB must keep all rows");
            }
            // Concurrent in-place upgrade to v24 after open_existing_project, before prune write.
            let sweep2 = ProjectDb::open_existing_project(&live_db, Some("gc"), probe_err).unwrap();
            Connection::open(&live_db).unwrap().pragma_update(None, "user_version", CURRENT_SCHEMA_VERSION + 1).unwrap();
            let err = sweep2.prune_cache_entries(None).unwrap_err();
            assert!(ProjectDb::is_newer_schema_err(&err), "concurrent v24 upgrade must fail closed: {err:#}");
            let live_rows: i64 =
                Connection::open(&live_db).unwrap().query_row("SELECT COUNT(*) FROM cache_entries", [], |r| r.get(0)).unwrap();
            assert_eq!(live_rows, 1, "concurrently upgraded v24 DB must keep all rows");
        }

        // 9. Foreign DBs with uncheckpointed WAL and missing -shm never get -shm created, even
        //    when table names collide or row text contains Layr DDL strings.
        for (name, sql) in [
            (
                "foreign-collide.sqlite",
                "PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0; \
                 CREATE TABLE layers(id INT); CREATE TABLE lines(id INT); CREATE TABLE commits(id INT); \
                 INSERT INTO layers VALUES (1);",
            ),
            (
                "foreign-notes.sqlite",
                "PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0; \
                 CREATE TABLE notes(body TEXT); \
                 INSERT INTO notes VALUES ('CREATE TABLE layers CREATE TABLE lines CREATE TABLE commits');",
            ),
        ] {
            let fp = dir.join(name);
            {
                let c = Connection::open(&fp).unwrap();
                let _ = c.set_db_config(SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true);
                c.execute_batch(sql).unwrap();
            }
            let _ = std::fs::remove_file(sidecar_path_for(&fp, "-shm"));
            assert!(has_nonempty_sidecar(&fp, "-wal"));
            assert!(missing_sidecar(&fp, "-shm"));
            assert!(ProjectDb::open_existing_project(&fp, None, probe_err).is_err());
            assert!(missing_sidecar(&fp, "-shm"), "{name}: rejected foreign WAL must not spawn -shm");
            assert!(!ProjectDb::is_unrecovered_layr_wal(&fp), "{name}: must not look like Layr WAL");
        }

        // 10. Empty WAL + missing -shm reuses the probe handle (<= 2 DbOpens) and still fails
        //     closed when an exclusive lock is held.
        {
            let ep = dir.join("empty-wal.sqlite");
            drop(ProjectDb::open(&ep).unwrap());
            let wal = sidecar_path_for(&ep, "-wal");
            let shm = sidecar_path_for(&ep, "-shm");
            std::fs::write(&wal, b"").unwrap();
            let _ = std::fs::remove_file(&shm);
            cost::enable();
            let before_opens = cost::snapshot().get(Cost::DbOpens);
            drop(ProjectDb::open_layr_probe(&ep).unwrap());
            let opens = cost::snapshot().get(Cost::DbOpens) - before_opens;
            assert!(opens <= 2, "empty-WAL probe must reuse handle (<=2 opens), got {opens}");
            assert!(missing_sidecar(&ep, "-shm"));
            let locker = Connection::open(&ep).unwrap();
            locker.execute_batch("PRAGMA locking_mode=EXCLUSIVE; BEGIN EXCLUSIVE;").unwrap();
            let _ = std::fs::remove_file(&shm);
            std::fs::write(&wal, b"").unwrap();
            assert_eq!(ProjectDb::probe_layr_project_db(&ep), None, "exclusive lock must fail closed");
            locker.execute_batch("ROLLBACK; PRAGMA locking_mode=NORMAL;").unwrap();
        }

        // 11. Rejected v24 and v22 sweeps keep their uncheckpointed WAL intact on drop.
        for (lbl, target_ver) in [("sweep-v24-wal", CURRENT_SCHEMA_VERSION + 1), ("sweep-v22-wal", CURRENT_SCHEMA_VERSION - 1)] {
            let sp = dir.join(format!("{lbl}.sqlite"));
            let d = ProjectDb::open(&sp).unwrap();
            d.write(|tx| {
                tx.execute(
                    "INSERT INTO cache_entries(commit_oid, cache_name, os, arch, toolchain, tree_id, baseline_mtime, bytes, created_at, last_used_at, format)
                     VALUES ('c1','build','linux','x86_64','tc','aa',1,100,1,1,'tree')",
                    [],
                )?;
                Ok(())
            })
            .unwrap();
            drop(d);
            let sweep = ProjectDb::open_existing_project(&sp, Some("gc"), probe_err).unwrap();
            {
                let c = Connection::open(&sp).unwrap();
                let _ = c.set_db_config(SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true);
                c.execute_batch(&format!("PRAGMA wal_autocheckpoint=0; PRAGMA user_version = {target_ver};")).unwrap();
            }
            let wal = sidecar_path_for(&sp, "-wal");
            let wal_before = std::fs::read(&wal).unwrap();
            assert!(!wal_before.is_empty());
            assert!(sweep.prune_cache_entries(None).is_err());
            drop(sweep);
            assert_eq!(std::fs::read(&wal).unwrap(), wal_before, "{lbl}: drop must not checkpoint WAL");
        }

        // 12. Valid checkpointed main DB whose uncheckpointed WAL dropped core tables (missing -shm)
        //     fails closed without spawning original -shm, and meters DbOpens during isolated WAL probe.
        {
            let dp = dir.join("dropped-in-wal.sqlite");
            drop(ProjectDb::open(&dp).unwrap());
            {
                let c = Connection::open(&dp).unwrap();
                let _ = c.set_db_config(SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true);
                c.execute_batch("PRAGMA wal_autocheckpoint=0; DROP TABLE layers; DROP TABLE lines; DROP TABLE commits;").unwrap();
            }
            let _ = std::fs::remove_file(sidecar_path_for(&dp, "-shm"));
            cost::enable();
            let before = cost::snapshot().get(Cost::DbOpens);
            assert!(ProjectDb::open_existing_project(&dp, None, probe_err).is_err());
            assert!(cost::snapshot().get(Cost::DbOpens) > before, "isolated WAL probe must meter Cost::DbOpens");
            assert!(missing_sidecar(&dp, "-shm"), "WAL-dropped foreign DB must not create original -shm");
        }

        // 13. Valid >17 MiB uncheckpointed WAL-only DB with missing -shm recovers cleanly.
        {
            let bp = dir.join("big-wal.sqlite");
            {
                let c = Connection::open(&bp).unwrap();
                let _ = c.set_db_config(SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true);
                c.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;").unwrap();
                c.execute_batch(SCHEMA).unwrap();
                c.execute_batch("PRAGMA user_version = 23;").unwrap();
                let blob = "x".repeat(1_000_000);
                for i in 0..18 {
                    c.execute(
                        "INSERT INTO layer_pins(layer, path_glob, pinned_at) VALUES('main', ?1, ?2)",
                        params![format!("p{i}-{blob}"), i],
                    )
                    .unwrap();
                }
            }
            let _ = std::fs::remove_file(sidecar_path_for(&bp, "-shm"));
            assert!(std::fs::metadata(sidecar_path_for(&bp, "-wal")).unwrap().len() > 17 * 1024 * 1024);
            let recovered = ProjectDb::open_existing_project(&bp, None, probe_err).unwrap();
            let cnt: i64 = recovered.read(|c| Ok(c.query_row("SELECT COUNT(*) FROM layer_pins", [], |r| r.get(0))?)).unwrap();
            assert_eq!(cnt, 18);
        }

        // 14. Exclusive lock with committed nonempty WAL + missing -shm stays within the 5s deadline,
        //     and a handle opened after a short wait restores the full 5s busy_timeout on SharedConn.
        {
            let lp = dir.join("locked-wal.sqlite");
            drop(ProjectDb::open(&lp).unwrap());
            let locker = Connection::open(&lp).unwrap();
            let _ = locker.set_db_config(SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true);
            locker
                .execute_batch(
                    "PRAGMA wal_autocheckpoint=0; INSERT INTO layer_pins(layer, path_glob, pinned_at) VALUES('main', 'lk', 1);",
                )
                .unwrap();
            assert!(has_nonempty_sidecar(&lp, "-wal"), "test #14 requires a committed nonempty WAL");
            locker.execute_batch("PRAGMA locking_mode=EXCLUSIVE; BEGIN EXCLUSIVE;").unwrap();
            let _ = std::fs::remove_file(sidecar_path_for(&lp, "-shm"));
            let t0 = Instant::now();
            assert!(ProjectDb::open_existing_project(&lp, None, probe_err).is_err());
            let elapsed = t0.elapsed();
            assert!(elapsed < Duration::from_secs(7), "locked missing-SHM open exceeded 5s deadline: {elapsed:?}");
            locker.execute_batch("ROLLBACK; PRAGMA locking_mode=NORMAL;").unwrap();
            drop(locker);
            let reopened = ProjectDb::open_existing_inner(&lp, None, Some(&probe_err), None, Duration::from_millis(250)).unwrap();
            let bt: i64 = reopened.read(|c| Ok(c.pragma_query_value(None, "busy_timeout", |r| r.get(0))?)).unwrap();
            assert_eq!(bt, BUSY_TIMEOUT.as_millis() as i64, "cached SharedConn must restore BUSY_TIMEOUT");
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}
