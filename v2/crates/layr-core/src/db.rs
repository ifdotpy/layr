//! Per-project SQLite WAL database (`~/.layr/projects/<project>/meta.sqlite`).
//! Enforces the Millisecond-Transaction Invariant (ADR-0002): transactions hold locks
//! ONLY for pure metadata reads/writes, never across filesystem scans, builds, or network I/O.

use anyhow::{Context, Result};
use rusqlite::{Connection, Transaction};
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Clone, Debug)]
pub struct ProjectDb {
    path: PathBuf,
}

const SCHEMA: &str = r#"
PRAGMA journal_mode = WAL;
PRAGMA synchronous = NORMAL;
PRAGMA foreign_keys = ON;
PRAGMA busy_timeout = 5000;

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
    created_at INTEGER NOT NULL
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
    PRIMARY KEY (commit_oid, cache_name, os, arch, toolchain)
);
CREATE INDEX IF NOT EXISTS idx_cache_lru ON cache_entries(last_used_at);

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

const CURRENT_SCHEMA_VERSION: i32 = 6;

impl ProjectDb {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        let existed = path.is_file();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let db = Self { path };
        if existed {
            if let Ok(conn) = db.connect() {
                let ver: i32 = conn
                    .pragma_query_value(None, "user_version", |r| r.get(0))
                    .unwrap_or(0);
                if ver >= CURRENT_SCHEMA_VERSION {
                    return Ok(db);
                }
            }
        }
        db.init_schema()?;
        Ok(db)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn connect(&self) -> Result<Connection> {
        let conn = Connection::open(&self.path)
            .with_context(|| format!("open sqlite {}", self.path.display()))?;
        conn.busy_timeout(Duration::from_millis(5000))?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        Ok(conn)
    }

    fn init_schema(&self) -> Result<()> {
        let conn = self.connect()?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.execute_batch(SCHEMA)?;
        drop(conn);
        // Non-destructive forward migration for existing meta.sqlite databases (ADR-0009),
        // serialized inside an IMMEDIATE write transaction so concurrent first opens never race.
        self.write(|tx| {
            let has_col = |table: &str, col_name: &str| -> Result<bool> {
                let mut stmt = tx.prepare(&format!("PRAGMA table_info({table})"))?;
                let found = stmt
                    .query_map([], |r| r.get::<_, String>(1))?
                    .filter_map(|r| r.ok())
                    .any(|col| col == col_name);
                Ok(found)
            };
            if !has_col("layers", "remote_url")? {
                tx.execute("ALTER TABLE layers ADD COLUMN remote_url TEXT", [])?;
            }
            if !has_col("changes", "expected_target_oid")? {
                tx.execute("ALTER TABLE changes ADD COLUMN expected_target_oid TEXT", [])?;
            }
            if !has_col("changes", "source_head_oid")? {
                tx.execute("ALTER TABLE changes ADD COLUMN source_head_oid TEXT", [])?;
            }
            if !has_col("changes", "paths_json")? {
                tx.execute("ALTER TABLE changes ADD COLUMN paths_json TEXT NOT NULL DEFAULT '[]'", [])?;
            }
            if !has_col("lines", "unlanded_paths_json")? {
                tx.execute("ALTER TABLE lines ADD COLUMN unlanded_paths_json TEXT NOT NULL DEFAULT '[]'", [])?;
            }
            if !has_col("lines", "pending_from_heads_json")? {
                tx.execute("ALTER TABLE lines ADD COLUMN pending_from_heads_json TEXT", [])?;
            }
            tx.pragma_update(None, "user_version", CURRENT_SCHEMA_VERSION)?;
            Ok(())
        })
    }

    /// Execute a short read-only metadata query.
    pub fn read<T>(&self, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        let conn = self.connect()?;
        f(&conn)
    }

    /// Execute a short IMMEDIATE write transaction (millisecond-transaction invariant).
    pub fn write<T>(&self, f: impl FnOnce(&Transaction<'_>) -> Result<T>) -> Result<T> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let out = f(&tx)?;
        tx.commit()?;
        Ok(out)
    }
}
