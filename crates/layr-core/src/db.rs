//! Per-project SQLite WAL database (`~/.layr/projects/<project>/meta.sqlite`).
//! Enforces the Millisecond-Transaction Invariant (ADR-0002): transactions hold locks
//! ONLY for pure metadata reads/writes, never across filesystem scans, builds, or network I/O.

use anyhow::{Context, Result};
use rusqlite::{Connection, Transaction};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

fn attach_cost_trace(conn: &mut Connection) {
    layr_objects::cost::inc(layr_objects::cost::Cost::DbOpens);
    if layr_objects::cost::is_enabled() {
        let _ = conn.trace_v2(
            rusqlite::trace::TraceEventCodes::SQLITE_TRACE_STMT,
            Some(|_: rusqlite::trace::TraceEvent<'_>| {
                layr_objects::cost::inc(layr_objects::cost::Cost::SqlStatements);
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

const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// A handle to one project database. Clones share one reusable connection, so a command that
/// opens its `Repo` once opens SQLite once. Every `read`/`write` call still runs in autocommit
/// mode or in its own short transaction: no transaction, and so no snapshot, spans two calls,
/// and each call sees every commit made before it starts, exactly like a fresh connection.
#[derive(Clone)]
pub struct ProjectDb {
    path: PathBuf,
    shared: Arc<Mutex<Option<SharedConn>>>,
}

/// The reusable connection and the identity of the file it opened, so a replaced
/// `meta.sqlite` (project removed and created again) is never served from the old file.
struct SharedConn {
    conn: Connection,
    file: (u64, u64),
}

impl std::fmt::Debug for ProjectDb {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProjectDb").field("path", &self.path).finish()
    }
}

#[cfg(unix)]
fn file_identity(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(path).ok().map(|m| (m.dev(), m.ino()))
}

// Without a stable file identity, with_conn opens a fresh connection rather
// than risking reads against a replaced project database.
#[cfg(not(unix))]
fn file_identity(_: &Path) -> Option<(u64, u64)> {
    None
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
            rusqlite::params![commit, self.cache_name, self.os, self.arch, self.toolchain,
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
            let rows = stmt
                .query_map(rusqlite::params![commit, self.cache_name, self.os, self.arch, self.toolchain, sibling], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                })?;
            rows.collect::<rusqlite::Result<_>>()?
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
        let delete = |toolchain: &str| {
            tx.execute(
                "DELETE FROM cache_entries WHERE commit_oid=?1 AND cache_name=?2 AND os=?3 AND arch=?4 AND toolchain=?5",
                rusqlite::params![commit, self.cache_name, self.os, self.arch, toolchain],
            )
        };
        if let Some((win_tc, _, win_used)) = winner {
            delete(if win_tc == &self.toolchain { &sibling } else { &self.toolchain })?;
            if max_used > *win_used {
                tx.execute(
                    "UPDATE cache_entries SET last_used_at=?1 WHERE commit_oid=?2 AND cache_name=?3 AND os=?4 AND arch=?5 AND toolchain=?6",
                    rusqlite::params![max_used, commit, self.cache_name, self.os, self.arch, win_tc],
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
        rusqlite::params![id, target_kind, target_id, kind, author_peer, signature, payload_json, blobs_json, created_at],
    )?)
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

impl std::fmt::Display for LegacySchemaError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for LegacySchemaError {}

fn wal_path_for(path: &Path) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push("-wal");
    PathBuf::from(os)
}

fn ro_uri(path: &Path, mode: &str) -> String {
    let enc = path.to_string_lossy().replace('%', "%25").replace('?', "%3F").replace('#', "%23");
    if mode.is_empty() { format!("file:{enc}?mode=ro") } else { format!("file:{enc}?mode=ro&{mode}") }
}

impl ProjectDb {
    pub fn is_legacy_schema_err(err: &anyhow::Error) -> bool {
        err.downcast_ref::<LegacySchemaError>().is_some()
    }

    pub(crate) fn legacy_schema_err(path: &Path, ver: i32) -> anyhow::Error {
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
        let conn = Self::open_ro_wal_aware(path).ok()?;
        conn.pragma_query_value(None, "user_version", |r| r.get::<_, i32>(0)).ok()
    }

    /// Open an existing database strictly read-only without creating `-wal`/`-shm` sidecars when
    /// no non-empty WAL is present, and without checkpointing or mutating an existing WAL.
    pub(crate) fn open_ro_wal_aware(path: &Path) -> Result<Connection> {
        let has_wal = wal_path_for(path).symlink_metadata().is_ok_and(|m| m.is_file() && m.len() > 0);
        let mut conn = if !has_wal {
            let flags = rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
                | rusqlite::OpenFlags::SQLITE_OPEN_URI
                | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX;
            Connection::open_with_flags(ro_uri(path, "immutable=1"), flags)
                .with_context(|| format!("open sqlite read-only {}", path.display()))?
        } else {
            let flags = rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX;
            match Connection::open_with_flags(path, flags) {
                Ok(c) => c,
                Err(e) => {
                    if let Some(c) = Self::probe_connection(path, false, false) {
                        return Ok(c);
                    }
                    return Err(e).with_context(|| format!("open sqlite read-only {}", path.display()));
                }
            }
        };
        configure_conn(&mut conn, BUSY_TIMEOUT, false)?;
        Ok(conn)
    }

    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        if path.is_file() {
            return Self::open_existing(&path);
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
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

    /// [`Self::probe_layr_project_db`] that keeps the read-only probe connection of a Layr
    /// project DB, so a caller that reads next needs no second open. `Err` carries the verdict.
    pub fn open_layr_probe(path: &Path) -> std::result::Result<Connection, Option<bool>> {
        Self::inspect_project(path, false)
    }

    pub(crate) fn inspect_project(path: &Path, recover: bool) -> std::result::Result<Connection, Option<bool>> {
        use std::io::Read;
        match std::fs::metadata(path) {
            Ok(m) if m.is_file() && m.len() < 16 => return Err(Some(false)),
            Ok(m) if m.is_file() => {}
            Ok(_) => return Err(Some(false)),
            Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => {
                return Err(Some(false));
            }
            Err(_) => return Err(None),
        }
        let inspect = |conn: &Connection| {
            conn.busy_timeout(BUSY_TIMEOUT)?;
            conn.query_row(
                "SELECT \
                 (SELECT COUNT(*) FROM pragma_table_info('layers') WHERE name IN ('name','visibility','wrapped_keys_json','paths_json')) \
                 + (SELECT COUNT(*) FROM pragma_table_info('lines') WHERE name IN ('name','path','layer_heads_json','change_id')) \
                 + (SELECT COUNT(*) FROM pragma_table_info('commits') WHERE name IN ('oid','layer','tree_id','message_blob'))",
                [],
                |r| r.get::<_, i64>(0),
            )
        };
        // Open through SQLite directly without a raw `fs::File::open` on valid databases so we
        // never release process-wide POSIX `fcntl` locks held by another SQLite connection.
        let mut conn = Self::probe_connection(path, false, recover).ok_or(None)?;
        let mut columns = inspect(&conn);
        // An exclusive writer can checkpoint and remove -shm while this
        // read-only probe waits for it. Reopen once against the new WAL state.
        if columns.as_ref().is_err_and(|e| e.sqlite_error_code() == Some(rusqlite::ErrorCode::CannotOpen)) {
            drop(conn);
            conn = Self::probe_connection(path, true, recover).ok_or(None)?;
            columns = inspect(&conn);
        }
        match columns {
            Ok(12) => Ok(conn),
            Ok(_) => Err(Some(false)),
            Err(e) if e.sqlite_error_code() == Some(rusqlite::ErrorCode::NotADatabase) => {
                // Distinguish plain non-SQLite files (`Some(false)`) from a corrupted SQLite header (`None`).
                drop(conn);
                let Ok(mut f) = std::fs::File::open(path) else {
                    return Err(None);
                };
                let mut hdr = [0u8; 16];
                match f.read_exact(&mut hdr) {
                    Ok(()) if &hdr == b"SQLite format 3\0" => Err(None),
                    Ok(()) => Err(Some(false)),
                    Err(ioe) if ioe.kind() == std::io::ErrorKind::UnexpectedEof => Err(Some(false)),
                    Err(_) => Err(None),
                }
            }
            Err(_) => Err(None),
        }
    }

    /// Short read-only inspection of meta.sqlite. Never initialize or migrate a project.
    pub fn open_probe(path: &Path) -> Option<Connection> {
        Self::probe_connection(path, false, false)
    }

    fn probe_connection(path: &Path, after_cantopen: bool, recover: bool) -> Option<Connection> {
        // A read-only connection can rebuild -shm. Allow this only during
        // explicit project open. Discovery and dry runs must leave no files.
        // Only after SQLite has checked the lock and failed to open -shm
        // may we read a checkpointed database with an empty WAL directly.
        let mode = match wal_path_for(path).symlink_metadata() {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => "immutable=1",
            Ok(m) if after_cantopen && m.is_file() && m.len() == 0 => "immutable=1",
            Ok(m) if recover && m.is_file() && m.len() > 0 => "",
            _ => "readonly_shm=1",
        };
        let uri = ro_uri(path, mode);
        let flags = rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
            | rusqlite::OpenFlags::SQLITE_OPEN_URI
            | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = Connection::open_with_flags(&uri, flags);
        // Once the 16-byte SQLite header matched, ANY open/query error (including NotADatabase on
        // corrupted header bytes like byte 21, DatabaseCorrupt, Busy, or Locked) fails closed (`None`).
        let mut conn = conn.ok()?;
        configure_conn(&mut conn, Duration::from_millis(50), false).ok()?;
        Some(conn)
    }

    pub fn is_layr_project_db(path: &Path) -> bool {
        Self::probe_layr_project_db(path) == Some(true)
    }

    /// Open an already-existing SQLite database without `SQLITE_OPEN_CREATE` so concurrent
    /// clone-abort cleanup cannot be raced by an opener recreating `meta.sqlite`.
    /// Disables close-time WAL checkpointing before reading `user_version` so rejected legacy
    /// databases (including those with an uncheckpointed WAL) are never mutated or checkpointed,
    /// while healthy v23 databases pay zero extra SQLite opens or queries.
    pub fn open_existing(path: impl AsRef<Path>) -> Result<Self> {
        use rusqlite::config::DbConfig;
        let path = path.as_ref().to_path_buf();
        if let Ok(m) = std::fs::metadata(&path)
            && m.len() > 0
            && m.len() < 512
        {
            anyhow::bail!("corrupt or truncated sqlite database {}", path.display());
        }
        let flags = rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let before = file_identity(&path);
        let mut conn =
            Connection::open_with_flags(&path, flags).with_context(|| format!("open existing sqlite {}", path.display()))?;
        let _ = conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true);
        let file = before.filter(|b| file_identity(&path) == Some(*b)); // no replace raced the open
        configure_conn(&mut conn, BUSY_TIMEOUT, true)?;
        let ver: i32 = conn
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .with_context(|| format!("read schema version of {}", path.display()))?;
        let db = Self::with_path(path.clone());
        if ver < CURRENT_SCHEMA_VERSION {
            let has_tables: bool = conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%')",
                    [],
                    |r| r.get(0),
                )
                .with_context(|| format!("read schema tables of {}", path.display()))?;
            if ver > 0 || has_tables {
                let has_wal = wal_path_for(&path).symlink_metadata().is_ok_and(|m| m.is_file() && m.len() > 0);
                if !has_wal {
                    // Clean up any empty temporary -wal/-shm sidecars created by opening a clean WAL DB.
                    let _ = conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, false);
                }
                return Err(Self::legacy_schema_err(&path, ver));
            }
            let _ = conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, false);
            drop(conn);
            db.init_schema()?;
        } else {
            let _ = conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, false);
            if let Some(file) = file {
                // Keep the connection that checked the schema as this handle's shared connection.
                *db.shared.lock().unwrap_or_else(|e| e.into_inner()) = Some(SharedConn { conn, file });
            }
        }
        Ok(db)
    }

    fn with_path(path: PathBuf) -> Self {
        Self { path, shared: Arc::new(Mutex::new(None)) }
    }

    /// Run `f` on this handle's shared connection, taken out of the slot so no lock is held
    /// while `f` runs: nested and racing calls open their own connection instead of waiting,
    /// and a panic drops it (rolling back its transaction) without poisoning the lock. It goes
    /// back only with no transaction open, so the next call never reads an old snapshot.
    fn with_conn<T>(&self, f: impl FnOnce(&mut Connection) -> Result<T>) -> Result<T> {
        let taken = self.shared.lock().unwrap_or_else(|e| e.into_inner()).take();
        let before = file_identity(&self.path);
        let mut shared = match taken.filter(|s| before == Some(s.file)) {
            Some(shared) => shared,
            // Keep a new connection only if no replace of the file raced its open.
            None => match (self.connect()?, before) {
                (conn, Some(file)) if file_identity(&self.path) == Some(file) => SharedConn { conn, file },
                (conn, _) => return f(&mut { conn }),
            },
        };
        let out = f(&mut shared.conn);
        let mut slot = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        if shared.conn.is_autocommit() && slot.is_none() {
            *slot = Some(shared);
        }
        out
    }

    /// True when the database was written by a newer Layr (higher `user_version`). Sweepers must
    /// then stop: the newer schema may hold roots this binary does not know.
    pub fn schema_is_newer_than_binary(&self) -> Result<bool> {
        let ver: i32 = self.read(|conn| Ok(conn.pragma_query_value(None, "user_version", |r| r.get(0))?))?;
        Ok(ver > CURRENT_SCHEMA_VERSION)
    }

    /// For sweepers scoped to one project: refuse before any row or folder changes.
    pub fn ensure_schema_not_newer(&self, what: &str) -> Result<()> {
        if self.schema_is_newer_than_binary()? {
            anyhow::bail!("{} was written by a newer Layr; upgrade Layr before running {what}", self.path.display());
        }
        Ok(())
    }

    /// For sweepers that walk every project: true means skip this one. An unreadable version
    /// also skips (fail closed). Prints why.
    pub fn skip_for_sweep(&self, what: &str) -> bool {
        match self.schema_is_newer_than_binary() {
            Ok(false) => false,
            Ok(true) => {
                eprintln!("warning: {what} skipped {}: written by a newer Layr", self.path.display());
                true
            }
            Err(e) => {
                eprintln!("warning: {what} skipped {}: schema version unreadable: {e:#}", self.path.display());
                true
            }
        }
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
        self.write(|tx| Ok(tx.execute(&sql, rusqlite::params![keep_entries as i64])?))
    }

    pub fn prune_action_cache_to_bytes(&self, max_bytes: u64) -> Result<usize> {
        self.prune_action_cache_to_bytes_keeping(max_bytes, max_bytes, &[])
    }

    fn ensure_action_cache_accounting_tx(tx: &Transaction<'_>) -> Result<u64> {
        if let Ok(total) = tx.query_row("SELECT total_bytes FROM action_cache_meta WHERE id = 1", [], |r| r.get::<_, i64>(0)) {
            return Ok(total.max(0) as u64);
        }
        tx.execute_batch(ACTION_CACHE_ACCOUNTING_DDL)?;
        let sum: i64 = tx.query_row("SELECT COALESCE(SUM(MAX(bytes, 0)), 0) FROM action_cache", [], |r| r.get(0))?;
        tx.execute("INSERT OR IGNORE INTO action_cache_meta(id, total_bytes) VALUES (1, ?1)", [sum])?;
        Ok(tx.query_row("SELECT total_bytes FROM action_cache_meta WHERE id = 1", [], |r| r.get::<_, i64>(0))?.max(0) as u64)
    }

    pub fn prune_action_cache_to_bytes_keeping(&self, trigger_bytes: u64, target_bytes: u64, keep: &[&str]) -> Result<usize> {
        // O(1) read fast path: skip full-table scans on every store, and never touch newer schemas.
        let fast: Option<(i32, Option<u64>)> = self.read(|c| {
            let ver: i32 = c.pragma_query_value(None, "user_version", |r| r.get(0))?;
            if ver > CURRENT_SCHEMA_VERSION {
                return Ok(Some((ver, None)));
            }
            let total = c
                .query_row("SELECT total_bytes FROM action_cache_meta WHERE id = 1", [], |r| r.get::<_, i64>(0))
                .ok()
                .map(|v| v.max(0) as u64);
            Ok(Some((ver, total)))
        })?;
        if let Some((ver, total_opt)) = fast {
            if ver > CURRENT_SCHEMA_VERSION {
                return Ok(0);
            }
            if let Some(total_now) = total_opt
                && total_now <= trigger_bytes
            {
                return Ok(0);
            }
        }
        self.write(|tx| {
            let ver: i32 = tx.pragma_query_value(None, "user_version", |r| r.get(0))?;
            if ver > CURRENT_SCHEMA_VERSION {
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
                    .query_map(rusqlite::params![cursor.0, cursor.1, cursor.2], |r| {
                        Ok((r.get(0)?, r.get::<_, i64>(1)?.max(0) as u64, r.get(2)?, r.get(3)?, r.get(4)?))
                    })?
                    .collect::<std::result::Result<_, _>>()?;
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
                    deleted += del_stmt.execute(rusqlite::params![key])?;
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
            Ok(tx.execute("DELETE FROM cache_entries WHERE rowid = ?1", rusqlite::params![rowid])? > 0)
        })
    }

    /// Delete all `cache_entries` rows (or only rows matching `cache_name`) for this project.
    pub fn prune_cache_entries(&self, cache_name: Option<&str>) -> Result<usize> {
        self.write(|tx| {
            let n = match cache_name {
                Some(name) => tx.execute("DELETE FROM cache_entries WHERE cache_name = ?1", rusqlite::params![name])?,
                None => tx.execute("DELETE FROM cache_entries", [])?,
            };
            Ok(n)
        })
    }

    /// Return `(cache_name, format, toolchain, entry_count, total_bytes)` groups for admin/status inspection.
    pub fn cache_entries_summary(&self) -> Result<Vec<(String, String, String, usize, u64)>> {
        self.query_vec(
            "SELECT cache_name, format, toolchain, COUNT(*), COALESCE(SUM(bytes), 0)
             FROM cache_entries
             GROUP BY cache_name, format, toolchain
             ORDER BY cache_name ASC, format ASC, toolchain ASC",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get::<_, i64>(3)?.max(0) as usize, r.get::<_, i64>(4)?.max(0) as u64)),
        )
    }

    /// Total recorded cache bytes (`cache_entries` + `action_cache`) for this project.
    pub fn total_cache_bytes(&self) -> Result<u64> {
        self.read(|conn| {
            let c: i64 = conn.query_row("SELECT COALESCE(SUM(bytes), 0) FROM cache_entries", [], |r| r.get(0))?;
            let a: i64 = conn.query_row("SELECT COALESCE(SUM(bytes), 0) FROM action_cache", [], |r| r.get(0))?;
            Ok(c.max(0) as u64 + a.max(0) as u64)
        })
    }

    pub fn connect(&self) -> Result<Connection> {
        let mut conn = Connection::open(&self.path).with_context(|| format!("open sqlite {}", self.path.display()))?;
        configure_conn(&mut conn, BUSY_TIMEOUT, true)?;
        Ok(conn)
    }

    fn init_schema(&self) -> Result<()> {
        *self.shared.lock().unwrap_or_else(|e| e.into_inner()) = None;
        let conn = self.connect()?;
        let mode: String = conn
            .pragma_update_and_check(None, "journal_mode", "WAL", |r| r.get(0))
            .with_context(|| format!("enable WAL journal_mode on {}", self.path.display()))?;
        if !mode.eq_ignore_ascii_case("wal") {
            anyhow::bail!("failed to enable SQLite WAL journal_mode on {} (got '{mode}')", self.path.display());
        }
        drop(conn);
        // Serialize fresh schema creation and check both user_version and sqlite_master inside
        // one IMMEDIATE write transaction so concurrent first opens never race.
        self.write(|tx| {
            let ver: i32 = tx.pragma_query_value(None, "user_version", |r| r.get(0))?;
            if ver >= CURRENT_SCHEMA_VERSION {
                return Ok(());
            }
            let has_tables: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%')",
                [],
                |r| r.get(0),
            )?;
            if ver > 0 || has_tables {
                return Err(Self::legacy_schema_err(&self.path, ver));
            }
            tx.execute_batch(SCHEMA)?;
            tx.execute_batch(ACTION_CACHE_ACCOUNTING_DDL)?;
            tx.execute("INSERT OR IGNORE INTO action_cache_meta(id, total_bytes) VALUES (1, 0)", [])?;
            tx.execute_batch(STAT_CACHE_DDL)?;
            tx.pragma_update(None, "user_version", CURRENT_SCHEMA_VERSION)?;
            Ok(())
        })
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
    pub fn query_vec<T, P: rusqlite::Params>(
        &self,
        sql: &str,
        params: P,
        map: impl FnMut(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
    ) -> Result<Vec<T>> {
        self.read(|conn| {
            let mut stmt = conn.prepare(sql)?;
            let rows = stmt.query_map(params, map)?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// Query an optional single mapped row in one short read connection.
    pub fn query_opt<T, P: rusqlite::Params>(
        &self,
        sql: &str,
        params: P,
        map: impl FnOnce(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
    ) -> Result<Option<T>> {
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
            if conn.is_readonly(rusqlite::MAIN_DB)? {
                return Err(rusqlite::Error::SqliteFailure(
                    rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_READONLY),
                    Some("attempt to write a readonly database".into()),
                )
                .into());
            }
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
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
        layr_objects::cost::inc(layr_objects::cost::Cost::SqlWriteTxns);
        self.with_conn(|conn| {
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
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
}
