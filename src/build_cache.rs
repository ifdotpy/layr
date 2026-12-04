//! Native stateless compilation cache (`layr build-cache` and `layr-cc` multicall wrapper).
//!
//! Drop-in replacement for `sccache` for both C/C++/ObjC/ObjC++ (`clang`, `clang++`, `gcc`,
//! `g++`, `cc`, `c++`) and Rust (`RUSTC_WRAPPER=layr-cc`):
//! - Zero background daemon and zero TCP ports (never collides with VM port forwarding).
//! - L1 local content-addressed store using zero-copy APFS `clonefile` / Linux `FICLONE`
//!   with configurable byte limit (`LAYR_BUILD_CACHE_LIMIT`, default 60 GiB).
//! - L2 optional shared S3-compatible store (Garage, MinIO, R2, AWS S3) via `layr_store::s3`
//!   with zstd compression, BLAKE3 verification, fast connect timeout, and 30 s offline
//!   auto-fallback stamp so an unreachable remote never blocks or slows a build.
//! - Direct Mode (hashes `.d` depfile inputs without running the preprocessor) plus
//!   Preprocessor Mode fallback for cross-branch / cross-machine C/C++ hits.

use crate::byte_size::human_size;
use crate::cache_limit::parse_size;
use anyhow::{anyhow, bail, Context, Result};
use layr_hashers::{FastCryptographic, PurposeHasher};
use layr_store::aws::Credentials;
use layr_store::s3::S3;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Multicall argv0 name (`ln -s layr layr-cc`).
pub const MULTICALL_NAME: &str = "layr-cc";
/// Schema version mixed into every cache key.
const SCHEMA_VERSION: &str = "layr-bc-v1";
/// Default local cache limit: 60 GiB.
const DEFAULT_LIMIT: u64 = 60 << 30;
/// Maximum remote bundle size after decompression (256 MiB).
const MAX_REMOTE_ENTRY: usize = 256 << 20;
/// How long an unreachable remote S3 endpoint is skipped before re-probing.
const REMOTE_DOWN_TTL_SECS: u64 = 30;
/// Maximum size of a single file to read into memory when computing dep hashes via streaming.
const HASH_BUF_BYTES: usize = 128 << 10;

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Entry point for `layr-cc <compiler> <args...>` multicall dispatch.
pub fn run_multicall(args: &[String]) -> i32 {
    run_exec(args)
}

/// Entry point for `layr build-cache <subcommand> [<args...>]`.
pub fn run_cli(args: &[String]) -> i32 {
    match args.first().map(String::as_str) {
        None | Some("-h" | "--help" | "help") => {
            print!("{}", USAGE);
            0
        }
        Some("exec") => {
            let rest = &args[1..];
            let cmd = if rest.first().map(String::as_str) == Some("--") { &rest[1..] } else { rest };
            run_exec(cmd)
        }
        Some("stats") => {
            let json = args.iter().any(|a| a == "--json");
            match show_stats(&cache_root(), json) {
                Ok(()) => 0,
                Err(e) => {
                    eprintln!("layr build-cache stats: {e:#}");
                    1
                }
            }
        }
        Some("zero-stats") => match reset_stats(&cache_root()) {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("layr build-cache zero-stats: {e:#}");
                1
            }
        },
        Some("gc") => {
            let mut limit = configured_limit();
            let mut i = 1;
            while i < args.len() {
                match args[i].as_str() {
                    "--limit" if i + 1 < args.len() => {
                        let raw = &args[i + 1];
                        if raw == "off" {
                            limit = None;
                        } else if let Some(bytes) = parse_size(raw) {
                            limit = (bytes > 0).then_some(bytes);
                        } else {
                            eprintln!("layr build-cache gc: invalid --limit '{raw}'");
                            return 2;
                        }
                        i += 2;
                    }
                    other => {
                        eprintln!("layr build-cache gc: unknown argument '{other}'");
                        return 2;
                    }
                }
            }
            match run_gc(&cache_root(), limit) {
                Ok(report) => {
                    println!(
                        "layr build-cache gc: removed {} entries ({}), remaining {}",
                        report.removed,
                        human_size(report.freed_bytes),
                        human_size(report.remaining_bytes)
                    );
                    0
                }
                Err(e) => {
                    eprintln!("layr build-cache gc: {e:#}");
                    1
                }
            }
        }
        Some("_upload-l2") => {
            if let Some(entry_key) = args.get(1) {
                let root = cache_root();
                if let Some(s3) = RemoteS3::from_env(&root) {
                    if let Some(meta) = l1_read(&root, entry_key) {
                        s3.upload_from_l1(&root, entry_key, &meta);
                    }
                    if let Some(direct_key) = args.get(2) {
                        if let Ok(bytes) = fs::read(direct_path(&root, direct_key)) {
                            if let Ok(manifest) = serde_json::from_slice::<DirectManifest>(&bytes) {
                                s3.upload_direct_manifest(direct_key, &manifest);
                            }
                        }
                    }
                }
            }
            0
        }
        Some(other) => {
            eprintln!("layr build-cache: unknown subcommand '{other}'\n{USAGE}");
            2
        }
    }
}

const USAGE: &str = "usage: layr build-cache exec [--] <compiler> [<args>...]\n\
       layr build-cache stats [--json]\n\
       layr build-cache zero-stats\n\
       layr build-cache gc [--limit <size>]\n";

fn run_exec(cmd: &[String]) -> i32 {
    // Strip redundant self-wrapping (e.g. `layr-cc layr-cc clang ...` from build scripts/cc-rs).
    let mut slice = cmd;
    while let Some((first, rest)) = slice.split_first() {
        let base = Path::new(first).file_name().and_then(|s| s.to_str()).unwrap_or(first);
        if base == MULTICALL_NAME && !rest.is_empty() {
            slice = rest;
        } else {
            break;
        }
    }
    let Some((compiler, args)) = slice.split_first() else {
        eprintln!("usage: layr-cc <compiler> [<args>...]");
        return 2;
    };
    let root = cache_root();
    if std::env::var("LAYR_BUILD_CACHE_DISABLE").ok().as_deref() == Some("1") {
        record_stat(&root, StatDelta::passthrough_disabled());
        return passthrough(compiler, args);
    }
    let kind = detect_compiler(compiler);
    let outcome = match kind {
        CompilerKind::CCpp => exec_ccpp(&root, compiler, args),
        CompilerKind::Rustc => exec_rustc(&root, compiler, args),
        CompilerKind::Unknown => Ok(ExecResult::Passthrough),
    };
    match outcome {
        Ok(ExecResult::Handled(code)) => code,
        Ok(ExecResult::Passthrough) => {
            record_stat(&root, StatDelta::passthrough(kind));
            passthrough(compiler, args)
        }
        Err(_) => {
            record_stat(&root, StatDelta::error());
            passthrough(compiler, args)
        }
    }
}

fn passthrough(compiler: &str, args: &[String]) -> i32 {
    match Command::new(compiler).args(args).status() {
        Ok(status) => status.code().unwrap_or(1),
        Err(e) => {
            eprintln!("layr build-cache: failed to run '{compiler}': {e}");
            127
        }
    }
}

fn cache_root() -> PathBuf {
    if let Ok(dir) = std::env::var("LAYR_BUILD_CACHE_DIR") {
        if !dir.trim().is_empty() {
            return PathBuf::from(dir);
        }
    }
    if let Ok(root) = std::env::var("LAYR_ROOT") {
        if !root.trim().is_empty() {
            return PathBuf::from(root).join("build-cache");
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        if !home.trim().is_empty() {
            return PathBuf::from(home).join(".cache/layr-build-cache");
        }
    }
    std::env::temp_dir().join("layr-build-cache")
}

fn configured_limit() -> Option<u64> {
    match std::env::var("LAYR_BUILD_CACHE_LIMIT") {
        Ok(val) if val.trim() == "off" => None,
        Ok(val) => parse_size(&val).and_then(|n| (n > 0).then_some(n)).or(Some(DEFAULT_LIMIT)),
        Err(_) => Some(DEFAULT_LIMIT),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CompilerKind {
    CCpp,
    Rustc,
    Unknown,
}

fn detect_compiler(compiler: &str) -> CompilerKind {
    let base = Path::new(compiler).file_name().and_then(|s| s.to_str()).unwrap_or(compiler);
    let lower = base.to_ascii_lowercase();
    if lower == "rustc" || lower.starts_with("rustc-") || lower.ends_with("-rustc") {
        return CompilerKind::Rustc;
    }
    if matches!(lower.as_str(), "cc" | "c++" | "gcc" | "g++" | "clang" | "clang++")
        || lower.starts_with("clang-")
        || lower.starts_with("clang++-")
        || lower.starts_with("gcc-")
        || lower.starts_with("g++-")
        || lower.ends_with("-clang")
        || lower.ends_with("-clang++")
        || lower.ends_with("-gcc")
        || lower.ends_with("-g++")
    {
        return CompilerKind::CCpp;
    }
    CompilerKind::Unknown
}

enum ExecResult {
    Handled(i32),
    Passthrough,
}

// ---------------------------------------------------------------------------
// Stats & GC
// ---------------------------------------------------------------------------

#[derive(Default, Debug, Clone, Serialize, Deserialize)]
pub struct Stats {
    pub requests: u64,
    pub l1_hits: u64,
    pub l2_hits: u64,
    pub direct_hits: u64,
    pub misses: u64,
    pub passthrough: u64,
    #[serde(default)]
    pub passthrough_ccpp: u64,
    #[serde(default)]
    pub passthrough_rustc: u64,
    #[serde(default)]
    pub passthrough_unknown: u64,
    #[serde(default)]
    pub passthrough_disabled: u64,
    pub errors: u64,
    #[serde(default)]
    pub l2_errors: u64,
    #[serde(default)]
    pub l2_down_skips: u64,
    pub bytes_read: u64,
    pub bytes_written: u64,
}

#[derive(Default)]
struct StatDelta {
    requests: u64,
    l1_hits: u64,
    l2_hits: u64,
    direct_hits: u64,
    misses: u64,
    passthrough: u64,
    passthrough_ccpp: u64,
    passthrough_rustc: u64,
    passthrough_unknown: u64,
    passthrough_disabled: u64,
    errors: u64,
    l2_errors: u64,
    l2_down_skips: u64,
    bytes_read: u64,
    bytes_written: u64,
}

impl StatDelta {
    fn l1_hit(direct: bool, bytes: u64) -> Self {
        Self {
            requests: 1,
            l1_hits: 1,
            direct_hits: u64::from(direct),
            bytes_read: bytes,
            ..Self::default()
        }
    }
    fn l2_hit(bytes: u64) -> Self {
        Self { requests: 1, l2_hits: 1, bytes_read: bytes, ..Self::default() }
    }
    fn miss(bytes: u64) -> Self {
        Self { requests: 1, misses: 1, bytes_written: bytes, ..Self::default() }
    }
    fn passthrough(kind: CompilerKind) -> Self {
        Self {
            requests: 1,
            passthrough: 1,
            passthrough_ccpp: u64::from(matches!(kind, CompilerKind::CCpp)),
            passthrough_rustc: u64::from(matches!(kind, CompilerKind::Rustc)),
            passthrough_unknown: u64::from(matches!(kind, CompilerKind::Unknown)),
            ..Self::default()
        }
    }
    fn passthrough_disabled() -> Self {
        Self { requests: 1, passthrough: 1, passthrough_disabled: 1, ..Self::default() }
    }
    fn error() -> Self {
        Self { requests: 1, errors: 1, ..Self::default() }
    }
    fn l2_error() -> Self {
        Self { l2_errors: 1, ..Self::default() }
    }
    fn l2_down_skip() -> Self {
        Self { l2_down_skips: 1, ..Self::default() }
    }
}

fn record_stat(root: &Path, delta: StatDelta) {
    let _ = (|| -> Result<()> {
        fs::create_dir_all(root)?;
        let lock_file = fs::OpenOptions::new().create(true).write(true).truncate(false).open(root.join("stats.lock"))?;
        rustix::fs::flock(&lock_file, rustix::fs::FlockOperation::LockExclusive)?;
        let path = root.join("stats.json");
        let mut stats: Stats = fs::read(&path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
        stats.requests = stats.requests.saturating_add(delta.requests);
        stats.l1_hits = stats.l1_hits.saturating_add(delta.l1_hits);
        stats.l2_hits = stats.l2_hits.saturating_add(delta.l2_hits);
        stats.direct_hits = stats.direct_hits.saturating_add(delta.direct_hits);
        stats.misses = stats.misses.saturating_add(delta.misses);
        stats.passthrough = stats.passthrough.saturating_add(delta.passthrough);
        stats.passthrough_ccpp = stats.passthrough_ccpp.saturating_add(delta.passthrough_ccpp);
        stats.passthrough_rustc = stats.passthrough_rustc.saturating_add(delta.passthrough_rustc);
        stats.passthrough_unknown = stats.passthrough_unknown.saturating_add(delta.passthrough_unknown);
        stats.passthrough_disabled = stats.passthrough_disabled.saturating_add(delta.passthrough_disabled);
        stats.errors = stats.errors.saturating_add(delta.errors);
        stats.l2_errors = stats.l2_errors.saturating_add(delta.l2_errors);
        stats.l2_down_skips = stats.l2_down_skips.saturating_add(delta.l2_down_skips);
        stats.bytes_read = stats.bytes_read.saturating_add(delta.bytes_read);
        stats.bytes_written = stats.bytes_written.saturating_add(delta.bytes_written);
        atomic_write(&path, &serde_json::to_vec(&stats)?)?;
        Ok(())
    })();
}

fn reset_stats(root: &Path) -> Result<()> {
    fs::create_dir_all(root)?;
    let lock_file = fs::OpenOptions::new().create(true).write(true).truncate(false).open(root.join("stats.lock"))?;
    rustix::fs::flock(&lock_file, rustix::fs::FlockOperation::LockExclusive)?;
    atomic_write(&root.join("stats.json"), &serde_json::to_vec(&Stats::default())?)?;
    Ok(())
}

fn show_stats(root: &Path, json: bool) -> Result<()> {
    let stats: Stats = fs::read(root.join("stats.json")).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
    let (entries, disk_bytes) = measure_entries(root);
    let hits = stats.l1_hits.saturating_add(stats.l2_hits);
    let cacheable = hits.saturating_add(stats.misses);
    let hit_rate = if cacheable > 0 { (hits as f64) * 100.0 / (cacheable as f64) } else { 0.0 };
    let limit = configured_limit();
    let remote = RemoteS3::from_env_quiet(root).map(|r| format!("s3://{}/{}", r.bucket, r.prefix));
    if json {
        let payload = serde_json::json!({
            "cache_dir": root.display().to_string(),
            "limit_bytes": limit,
            "entries": entries,
            "disk_bytes": disk_bytes,
            "remote": remote,
            "requests": stats.requests,
            "l1_hits": stats.l1_hits,
            "l2_hits": stats.l2_hits,
            "direct_hits": stats.direct_hits,
            "misses": stats.misses,
            "passthrough": stats.passthrough,
            "passthrough_ccpp": stats.passthrough_ccpp,
            "passthrough_rustc": stats.passthrough_rustc,
            "passthrough_unknown": stats.passthrough_unknown,
            "passthrough_disabled": stats.passthrough_disabled,
            "errors": stats.errors,
            "l2_errors": stats.l2_errors,
            "l2_down_skips": stats.l2_down_skips,
            "hit_rate_pct": hit_rate,
            "bytes_read": stats.bytes_read,
            "bytes_written": stats.bytes_written,
        });
        println!("{}", serde_json::to_string_pretty(&payload)?);
    } else {
        println!("Cache dir         {}", root.display());
        println!("Cache size        {} ({} entries)", human_size(disk_bytes), entries);
        println!("Max cache size    {}", limit.map(human_size).unwrap_or_else(|| "off".to_string()));
        println!("Remote L2         {}", remote.unwrap_or_else(|| "none (local only)".to_string()));
        println!("Compile requests  {}", stats.requests);
        println!("Cache hits        {} (L1: {}, L2: {}, direct: {})", hits, stats.l1_hits, stats.l2_hits, stats.direct_hits);
        println!("Cache misses      {}", stats.misses);
        println!(
            "Passthrough       {} (cc/c++: {}, rustc: {}, unknown: {}, disabled: {})",
            stats.passthrough,
            stats.passthrough_ccpp,
            stats.passthrough_rustc,
            stats.passthrough_unknown,
            stats.passthrough_disabled,
        );
        println!("Errors            {} (L2 errors: {}, L2 cooldown skips: {})", stats.errors, stats.l2_errors, stats.l2_down_skips);
        println!("Hit rate          {hit_rate:.2} %");
    }
    Ok(())
}

struct GcReport {
    removed: usize,
    freed_bytes: u64,
    remaining_bytes: u64,
}

fn measure_entries(root: &Path) -> (usize, u64) {
    let entries_dir = root.join("entries");
    let mut count = 0usize;
    let mut bytes = 0u64;
    let Ok(buckets) = fs::read_dir(&entries_dir) else { return (0, 0) };
    for bucket in buckets.flatten() {
        let Ok(files) = fs::read_dir(bucket.path()) else { continue };
        for file in files.flatten() {
            let Ok(meta) = file.metadata() else { continue };
            if meta.is_file() {
                bytes = bytes.saturating_add(meta.len());
                if file.file_name().to_string_lossy().ends_with(".meta.json") {
                    count += 1;
                }
            }
        }
    }
    (count, bytes)
}

fn run_gc(root: &Path, limit: Option<u64>) -> Result<GcReport> {
    let entries_dir = root.join("entries");
    let Some(max_bytes) = limit else {
        let (_, total) = measure_entries(root);
        return Ok(GcReport { removed: 0, freed_bytes: 0, remaining_bytes: total });
    };
    if !entries_dir.is_dir() {
        return Ok(GcReport { removed: 0, freed_bytes: 0, remaining_bytes: 0 });
    }
    // Group files by entry key (<dir>/<64hex>).
    let mut groups: BTreeMap<PathBuf, (SystemTime, u64, Vec<PathBuf>)> = BTreeMap::new();
    for bucket in fs::read_dir(&entries_dir)?.flatten() {
        let Ok(files) = fs::read_dir(bucket.path()) else { continue };
        for file in files.flatten() {
            let path = file.path();
            let Ok(meta) = file.metadata() else { continue };
            if !meta.is_file() {
                continue;
            }
            let name = file.file_name().to_string_lossy().into_owned();
            if name.starts_with(".tmp.") {
                let _ = fs::remove_file(&path);
                continue;
            }
            let stem = name.split('.').next().unwrap_or(&name);
            let key_path = bucket.path().join(stem);
            let mtime = meta.modified().unwrap_or(UNIX_EPOCH);
            let entry = groups.entry(key_path).or_insert((mtime, 0, Vec::new()));
            if mtime > entry.0 {
                entry.0 = mtime;
            }
            entry.1 = entry.1.saturating_add(meta.len());
            entry.2.push(path);
        }
    }
    let mut total: u64 = groups.values().map(|g| g.1).sum();
    if total <= max_bytes {
        return Ok(GcReport { removed: 0, freed_bytes: 0, remaining_bytes: total });
    }
    let mut items: Vec<(SystemTime, u64, Vec<PathBuf>)> = groups.into_values().collect();
    items.sort_by_key(|(mtime, _, _)| *mtime);
    let mut removed = 0usize;
    let mut freed = 0u64;
    for (_, size, paths) in items {
        if total <= max_bytes {
            break;
        }
        for p in paths {
            let _ = fs::remove_file(&p);
        }
        total = total.saturating_sub(size);
        freed = freed.saturating_add(size);
        removed += 1;
    }
    Ok(GcReport { removed, freed_bytes: freed, remaining_bytes: total })
}

// ---------------------------------------------------------------------------
// L1 + L2 Entry Storage
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredOutput {
    /// Output filename (for Rust: filename inside --out-dir; for C/C++: "obj" or "dep").
    kind: String,
    name: String,
    size: u64,
    blake3: String,
    #[serde(default)]
    executable: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct EntryMeta {
    schema: String,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    #[serde(default)]
    dep_target: Option<String>,
    #[serde(default)]
    out_dir_prefix: Option<String>,
    #[serde(default)]
    cargo_out_dir: Option<String>,
    outputs: Vec<StoredOutput>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct DepFileRecord {
    path: String,
    size: u64,
    mtime_ns: i128,
    blake3: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct DirectManifest {
    entry_key: String,
    deps: Vec<DepFileRecord>,
    #[serde(default)]
    env_deps: Vec<(String, Option<String>)>,
}

fn entry_dir(root: &Path, key: &str) -> PathBuf {
    let prefix = key.get(..2).unwrap_or("00");
    root.join("entries").join(prefix)
}

fn entry_meta_path(root: &Path, key: &str) -> PathBuf {
    entry_dir(root, key).join(format!("{key}.meta.json"))
}

fn entry_out_path(root: &Path, key: &str, idx: usize) -> PathBuf {
    entry_dir(root, key).join(format!("{key}.out.{idx}"))
}

fn direct_path(root: &Path, key: &str) -> PathBuf {
    let prefix = key.get(..2).unwrap_or("00");
    root.join("direct").join(prefix).join(format!("{key}.json"))
}

fn l1_read(root: &Path, key: &str) -> Option<EntryMeta> {
    let meta_path = entry_meta_path(root, key);
    let bytes = fs::read(&meta_path).ok()?;
    let meta: EntryMeta = serde_json::from_slice(&bytes).ok()?;
    if meta.schema != SCHEMA_VERSION {
        return None;
    }
    for (idx, out) in meta.outputs.iter().enumerate() {
        let p = entry_out_path(root, key, idx);
        let Ok(m) = fs::metadata(&p) else { return None };
        if m.len() != out.size {
            return None;
        }
    }
    // Touch meta mtime for LRU ordering (best-effort).
    let _ = touch_now(&meta_path);
    Some(meta)
}

fn l1_write(root: &Path, key: &str, meta: &EntryMeta, source_files: &[PathBuf]) -> Result<u64> {
    let dir = entry_dir(root, key);
    fs::create_dir_all(&dir)?;
    let mut total = 0u64;
    for (idx, src) in source_files.iter().enumerate() {
        let dst = entry_out_path(root, key, idx);
        clone_or_copy_atomic(src, &dst)?;
        if let Ok(m) = fs::metadata(&dst) {
            total = total.saturating_add(m.len());
        }
    }
    let meta_bytes = serde_json::to_vec(meta)?;
    atomic_write(&entry_meta_path(root, key), &meta_bytes)?;
    Ok(total)
}

// ---------------------------------------------------------------------------
// L2 Shared S3 Remote (via layr_store::s3)
// ---------------------------------------------------------------------------

struct RemoteS3 {
    s3: S3,
    bucket: String,
    prefix: String,
    down_stamp: PathBuf,
}

impl RemoteS3 {
    fn from_env(root: &Path) -> Option<Self> {
        Self::from_env_inner(root, true)
    }

    fn from_env_quiet(root: &Path) -> Option<Self> {
        Self::from_env_inner(root, false)
    }

    fn from_env_inner(root: &Path, record_skips: bool) -> Option<Self> {
        let explicit_bucket = std::env::var("LAYR_BUILD_CACHE_S3_BUCKET").ok().filter(|s| !s.is_empty());
        let compat_enabled = std::env::var("ATTAR_SHARED_SCCACHE").ok().as_deref() == Some("1")
            || std::env::var("LAYR_BUILD_CACHE_S3_ENDPOINT").ok().is_some_and(|s| !s.is_empty());
        let bucket = explicit_bucket
            .or_else(|| if compat_enabled { std::env::var("SCCACHE_BUCKET").ok().filter(|s| !s.is_empty()) } else { None })?;
        let key_id = std::env::var("LAYR_BUILD_CACHE_S3_ACCESS_KEY")
            .or_else(|_| std::env::var("AWS_ACCESS_KEY_ID"))
            .ok()
            .filter(|s| !s.is_empty())?;
        let secret = std::env::var("LAYR_BUILD_CACHE_S3_SECRET_KEY")
            .or_else(|_| std::env::var("AWS_SECRET_ACCESS_KEY"))
            .ok()
            .filter(|s| !s.is_empty())?;
        let endpoint = std::env::var("LAYR_BUILD_CACHE_S3_ENDPOINT")
            .or_else(|_| std::env::var("SCCACHE_ENDPOINT"))
            .ok()
            .filter(|s| !s.is_empty());
        let region = std::env::var("LAYR_BUILD_CACHE_S3_REGION")
            .or_else(|_| std::env::var("SCCACHE_REGION"))
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "garage".to_string());
        let prefix = std::env::var("LAYR_BUILD_CACHE_S3_PREFIX")
            .or_else(|_| std::env::var("SCCACHE_S3_KEY_PREFIX"))
            .unwrap_or_default();
        let down_stamp = root.join("remote-down.stamp");
        if is_down_stamp_fresh(&down_stamp) {
            if record_skips {
                record_stat(root, StatDelta::l2_down_skip());
            }
            return None;
        }
        let client = reqwest::blocking::Client::builder()
            .user_agent("layr-build-cache")
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_millis(1500))
            .timeout(Duration::from_secs(20))
            .build()
            .ok()?;
        let creds = Credentials { key_id, secret, token: std::env::var("AWS_SESSION_TOKEN").ok() };
        let s3 = S3::new_with_client(&bucket, &region, creds, endpoint.as_deref(), client).ok()?;
        Some(Self { s3, bucket, prefix, down_stamp })
    }

    fn object_key(&self, key: &str) -> String {
        let p = self.prefix.trim_matches('/');
        let shard = key.get(..2).unwrap_or("00");
        if p.is_empty() {
            format!("layr-bc/v1/{shard}/{key}.zst")
        } else {
            format!("{p}/layr-bc/v1/{shard}/{key}.zst")
        }
    }

    fn direct_object_key(&self, key: &str) -> String {
        let p = self.prefix.trim_matches('/');
        let shard = key.get(..2).unwrap_or("00");
        if p.is_empty() {
            format!("layr-bc/v1/direct/{shard}/{key}.json.zst")
        } else {
            format!("{p}/layr-bc/v1/direct/{shard}/{key}.json.zst")
        }
    }

    fn fetch_direct_manifest(&self, root: &Path, direct_key: &str) -> bool {
        let obj_key = self.direct_object_key(direct_key);
        let frame = match self.s3.get_within(&obj_key, Some(4 * 1024 * 1024)) {
            Ok(Some(bytes)) => bytes,
            Ok(None) => return false,
            Err(_) => {
                mark_remote_down(&self.down_stamp);
                record_stat(root, StatDelta::l2_error());
                return false;
            }
        };
        let Ok(raw) = layr_store::zst::decompress_with_limit(&frame, None, 16 * 1024 * 1024) else {
            return false;
        };
        if serde_json::from_slice::<DirectManifest>(&raw).is_err() {
            return false;
        }
        let dst = direct_path(root, direct_key);
        if let Some(parent) = dst.parent() {
            let _ = fs::create_dir_all(parent);
        }
        atomic_write(&dst, &raw).is_ok()
    }

    fn upload_direct_manifest(&self, direct_key: &str, manifest: &DirectManifest) {
        let _ = (|| -> Result<()> {
            let raw = serde_json::to_vec(manifest)?;
            let frame = layr_store::zst::compress_level(&raw, 3)?;
            if frame.len() <= 4 * 1024 * 1024 && self.s3.put_new(&self.direct_object_key(direct_key), frame).is_err() {
                mark_remote_down(&self.down_stamp);
                if let Some(root) = self.down_stamp.parent() {
                    record_stat(root, StatDelta::l2_error());
                }
            }
            Ok(())
        })();
    }

    fn fetch_into_l1(&self, root: &Path, key: &str) -> Option<EntryMeta> {
        let obj_key = self.object_key(key);
        let frame = match self.s3.get_within(&obj_key, Some(MAX_REMOTE_ENTRY as u64)) {
            Ok(Some(bytes)) => bytes,
            Ok(None) => return None,
            Err(_) => {
                mark_remote_down(&self.down_stamp);
                record_stat(root, StatDelta::l2_error());
                return None;
            }
        };
        let (meta, payloads) = decode_bundle(&frame).ok()?;
        let dir = entry_dir(root, key);
        fs::create_dir_all(&dir).ok()?;
        for (idx, bytes) in payloads.iter().enumerate() {
            let expected = meta.outputs.get(idx)?;
            if blake3_bytes(bytes) != expected.blake3 {
                return None;
            }
            atomic_write(&entry_out_path(root, key, idx), bytes).ok()?;
        }
        let meta_bytes = serde_json::to_vec(&meta).ok()?;
        atomic_write(&entry_meta_path(root, key), &meta_bytes).ok()?;
        Some(meta)
    }

    fn upload_from_l1(&self, root: &Path, key: &str, meta: &EntryMeta) {
        let _ = (|| -> Result<()> {
            let mut payloads = Vec::with_capacity(meta.outputs.len());
            for idx in 0..meta.outputs.len() {
                payloads.push(fs::read(entry_out_path(root, key, idx))?);
            }
            let frame = encode_bundle(meta, &payloads)?;
            if frame.len() <= MAX_REMOTE_ENTRY && self.s3.put_new(&self.object_key(key), frame).is_err() {
                mark_remote_down(&self.down_stamp);
                record_stat(root, StatDelta::l2_error());
            }
            Ok(())
        })();
    }

    fn schedule_upload(
        &self,
        root: &Path,
        entry_key: &str,
        meta: &EntryMeta,
        direct: Option<(&str, &DirectManifest)>,
    ) {
        if std::env::var("LAYR_BUILD_CACHE_SYNC_L2").ok().as_deref() == Some("1") {
            self.upload_from_l1(root, entry_key, meta);
            if let Some((dk, manifest)) = direct {
                self.upload_direct_manifest(dk, manifest);
            }
            return;
        }
        if let Ok(exe) = std::env::current_exe() {
            let mut cmd = Command::new(exe);
            cmd.arg0("layr").arg("build-cache").arg("_upload-l2").arg(entry_key);
            if let Some((dk, _)) = direct {
                cmd.arg(dk);
            }
            cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
            // Detach into its own process group so callers reaping their job's process group
            // do not wait on or terminate background L2 uploads.
            #[cfg(unix)]
            cmd.process_group(0);
            if cmd.spawn().is_ok() {
                return;
            }
        }
        self.upload_from_l1(root, entry_key, meta);
        if let Some((dk, manifest)) = direct {
            self.upload_direct_manifest(dk, manifest);
        }
    }
}

fn encode_bundle(meta: &EntryMeta, payloads: &[Vec<u8>]) -> Result<Vec<u8>> {
    if meta.outputs.len() != payloads.len() {
        bail!("bundle output count mismatch");
    }
    let header = serde_json::to_vec(meta)?;
    let total_payload: usize = payloads.iter().map(Vec::len).sum();
    let mut raw = Vec::with_capacity(header.len() + 1 + total_payload);
    raw.extend_from_slice(&header);
    raw.push(b'\n');
    for p in payloads {
        raw.extend_from_slice(p);
    }
    layr_store::zst::compress_level(&raw, 3).context("compress build-cache bundle")
}

fn decode_bundle(frame: &[u8]) -> Result<(EntryMeta, Vec<Vec<u8>>)> {
    let raw = layr_store::zst::decompress_with_limit(frame, None, MAX_REMOTE_ENTRY)
        .context("decompress build-cache bundle")?;
    let nl = raw.iter().position(|&b| b == b'\n').ok_or_else(|| anyhow!("malformed bundle header"))?;
    let meta: EntryMeta = serde_json::from_slice(&raw[..nl]).context("parse bundle metadata")?;
    if meta.schema != SCHEMA_VERSION {
        bail!("unsupported bundle schema {}", meta.schema);
    }
    let mut cursor = nl + 1;
    let mut payloads = Vec::with_capacity(meta.outputs.len());
    for out in &meta.outputs {
        let len = usize::try_from(out.size).map_err(|_| anyhow!("output too large"))?;
        let end = cursor.checked_add(len).ok_or_else(|| anyhow!("bundle length overflow"))?;
        if end > raw.len() {
            bail!("truncated bundle payload");
        }
        payloads.push(raw[cursor..end].to_vec());
        cursor = end;
    }
    if cursor != raw.len() {
        bail!("trailing bytes in bundle");
    }
    Ok((meta, payloads))
}

fn is_down_stamp_fresh(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else { return false };
    let Ok(mtime) = meta.modified() else { return false };
    mtime.elapsed().is_ok_and(|d| d < Duration::from_secs(REMOTE_DOWN_TTL_SECS))
}

fn mark_remote_down(path: &Path) {
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let _ = fs::write(path, b"down\n");
}

// ---------------------------------------------------------------------------
// C / C++ / ObjC / ObjC++ Caching
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct CCppParsed {
    input: String,
    output: String,
    depfile: Option<String>,
    dep_target: Option<String>,
    pp_args: Vec<String>,
    compile_key_args: Vec<String>,
    extra_files: Vec<String>,
}

fn parse_ccpp_args(args: &[String]) -> Option<CCppParsed> {
    let mut has_c = false;
    let mut output: Option<String> = None;
    let mut depfile: Option<String> = None;
    let mut dep_target: Option<String> = None;
    let mut inputs: Vec<String> = Vec::new();
    let mut pp_args: Vec<String> = Vec::new();
    let mut compile_key_args: Vec<String> = Vec::new();
    let mut extra_files: Vec<String> = Vec::new();

    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if a.starts_with('@') || a == "-" {
            return None;
        }
        // Flags that disqualify caching.
        if matches!(
            a.as_str(),
            "-E" | "-S" | "-M" | "-MM" | "-fsyntax-only" | "--analyze" | "-save-temps" | "--save-temps" | "-fmodules" | "-emit-pch"
        ) || a.starts_with("-fmodule-file=")
            || a.starts_with("-ftime-trace")
            || a.starts_with("-save-temps=")
        {
            return None;
        }
        if a == "-x" {
            let next = args.get(i + 1)?;
            if next.contains("header") {
                return None;
            }
            pp_args.push(a.clone());
            pp_args.push(next.clone());
            compile_key_args.push(a.clone());
            compile_key_args.push(next.clone());
            i += 2;
            continue;
        }
        if a == "-c" {
            has_c = true;
            i += 1;
            continue;
        }
        if a == "-o" {
            output = Some(args.get(i + 1)?.clone());
            i += 2;
            continue;
        }
        if let Some(rest) = a.strip_prefix("-o") {
            if !rest.is_empty() {
                output = Some(rest.to_string());
                i += 1;
                continue;
            }
        }
        if a == "-MF" {
            depfile = Some(args.get(i + 1)?.clone());
            i += 2;
            continue;
        }
        if let Some(rest) = a.strip_prefix("-MF") {
            if !rest.is_empty() {
                depfile = Some(rest.to_string());
                i += 1;
                continue;
            }
        }
        if a == "-MT" || a == "-MQ" {
            dep_target = Some(args.get(i + 1)?.clone());
            i += 2;
            continue;
        }
        if let Some(rest) = a.strip_prefix("-MT").or_else(|| a.strip_prefix("-MQ")) {
            if !rest.is_empty() {
                dep_target = Some(rest.to_string());
                i += 1;
                continue;
            }
        }
        if matches!(a.as_str(), "-MD" | "-MMD" | "-MP" | "-MG") {
            i += 1;
            continue;
        }
        // Two-token flags whose second token is NOT an input source file.
        if matches!(
            a.as_str(),
            "-I" | "-isystem"
                | "-iquote"
                | "-idirafter"
                | "-F"
                | "-iframework"
                | "-isysroot"
                | "-D"
                | "-U"
                | "-target"
                | "-Xclang"
                | "-mllvm"
                | "-arch"
                | "-include"
                | "-imacros"
                | "-B"
                | "--sysroot"
                | "-resource-dir"
        ) {
            let next = args.get(i + 1)?;
            if a == "-include" || a == "-imacros" {
                extra_files.push(next.clone());
            }
            // Chromium clang plugin file arguments: `-Xclang -plugin-arg-unsafe-buffers -Xclang <path>`.
            if a == "-Xclang"
                && next == "-plugin-arg-unsafe-buffers"
                && args.get(i + 2).map(String::as_str) == Some("-Xclang")
            {
                if let Some(path_arg) = args.get(i + 3) {
                    extra_files.push(path_arg.clone());
                }
            }
            pp_args.push(a.clone());
            pp_args.push(next.clone());
            if !matches!(a.as_str(), "-I" | "-isystem" | "-iquote" | "-idirafter" | "-F" | "-iframework") {
                compile_key_args.push(a.clone());
                compile_key_args.push(next.clone());
            }
            i += 2;
            continue;
        }
        // Hash external auxiliary input files that change codegen (PGO, warning suppressions, etc.).
        for prefix in [
            "-fprofile-use=",
            "-fprofile-instr-use=",
            "-fprofile-sample-use=",
            "--warning-suppression-mappings=",
            "-fsanitize-ignorelist=",
            "-fsanitize-blacklist=",
        ] {
            if let Some(file_path) = a.strip_prefix(prefix) {
                extra_files.push(file_path.to_string());
            }
        }
        if a.starts_with('-') {
            pp_args.push(a.clone());
            if !(a.starts_with("-I") || a.starts_with("-isystem") || a.starts_with("-F")) {
                compile_key_args.push(a.clone());
            }
            i += 1;
            continue;
        }
        // Positional argument: source file.
        if is_ccpp_source(a) {
            inputs.push(a.clone());
            pp_args.push(a.clone());
            i += 1;
            continue;
        }
        return None;
    }

    if !has_c || inputs.len() != 1 {
        return None;
    }
    let output = output?;
    let input = inputs.into_iter().next()?;
    Some(CCppParsed { input, output, depfile, dep_target, pp_args, compile_key_args, extra_files })
}

fn is_ccpp_source(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    lower.ends_with(".c")
        || lower.ends_with(".cc")
        || lower.ends_with(".cpp")
        || lower.ends_with(".cxx")
        || lower.ends_with(".m")
        || lower.ends_with(".mm")
        || lower.ends_with(".s")
}

fn exec_ccpp(root: &Path, compiler: &str, args: &[String]) -> Result<ExecResult> {
    let Some(parsed) = parse_ccpp_args(args) else {
        return Ok(ExecResult::Passthrough);
    };
    let compiler_id = compiler_identity(root, compiler, &["--version"])?;
    let extra_hashes = hash_extra_files(&parsed.extra_files)?;
    let source_hash = blake3_file(Path::new(&parsed.input))?;

    // 1. Direct Mode lookup (no preprocessor spawn).
    let direct_key = compute_ccpp_direct_key(&compiler_id, args, &source_hash, &extra_hashes);
    if let Some(entry_key) = check_direct_manifest(root, &direct_key, None) {
        if let Some(meta) = l1_read(root, &entry_key) {
            let restored = restore_ccpp_outputs(root, &entry_key, &meta, &parsed)?;
            replay_stdio(&meta);
            record_stat(root, StatDelta::l1_hit(true, restored));
            return Ok(ExecResult::Handled(0));
        }
    }

    // 2. Preprocessor Mode lookup (works across branches and machines).
    let pp = Command::new(compiler)
        .arg("-E")
        .arg("-P")
        .args(&parsed.pp_args)
        .stdin(Stdio::null())
        .output()
        .context("run preprocessor")?;
    if !pp.status.success() {
        // Let the real compiler emit exact diagnostics.
        return Ok(ExecResult::Passthrough);
    }
    let pp_hash = blake3_bytes(&pp.stdout);
    let entry_key = compute_ccpp_entry_key(&compiler_id, &parsed.compile_key_args, &extra_hashes, &pp_hash);

    // 2a. L1 hit.
    if let Some(meta) = l1_read(root, &entry_key) {
        let restored = restore_ccpp_outputs(root, &entry_key, &meta, &parsed)?;
        if let Some(dep_path) = &parsed.depfile {
            let _ = save_ccpp_direct_manifest(root, &direct_key, &entry_key, Path::new(dep_path));
        }
        replay_stdio(&meta);
        record_stat(root, StatDelta::l1_hit(false, restored));
        return Ok(ExecResult::Handled(0));
    }

    // 2b. L2 shared S3 hit.
    let remote = RemoteS3::from_env(root);
    if let Some(ref s3) = remote {
        if let Some(meta) = s3.fetch_into_l1(root, &entry_key) {
            let restored = restore_ccpp_outputs(root, &entry_key, &meta, &parsed)?;
            if let Some(dep_path) = &parsed.depfile {
                let _ = save_ccpp_direct_manifest(root, &direct_key, &entry_key, Path::new(dep_path));
            }
            replay_stdio(&meta);
            record_stat(root, StatDelta::l2_hit(restored));
            return Ok(ExecResult::Handled(0));
        }
    }

    // 3. Cache miss: run real compiler.
    let output = Command::new(compiler).args(args).stdin(Stdio::null()).output().context("run compiler")?;
    let _ = std::io::stdout().write_all(&output.stdout);
    let _ = std::io::stderr().write_all(&output.stderr);
    let code = output.status.code().unwrap_or(1);
    if code != 0 {
        return Ok(ExecResult::Handled(code));
    }

    let obj_path = PathBuf::from(&parsed.output);
    if !obj_path.is_file() {
        return Ok(ExecResult::Handled(0));
    }
    let mut source_files = vec![obj_path.clone()];
    let mut stored_outputs = vec![StoredOutput {
        kind: "obj".to_string(),
        name: "obj".to_string(),
        size: fs::metadata(&obj_path)?.len(),
        blake3: blake3_file(&obj_path)?,
        executable: false,
    }];
    if let Some(dep_str) = &parsed.depfile {
        let dep_path = PathBuf::from(dep_str);
        if dep_path.is_file() {
            source_files.push(dep_path.clone());
            stored_outputs.push(StoredOutput {
                kind: "dep".to_string(),
                name: "dep".to_string(),
                size: fs::metadata(&dep_path)?.len(),
                blake3: blake3_file(&dep_path)?,
                executable: false,
            });
            let _ = save_ccpp_direct_manifest(root, &direct_key, &entry_key, &dep_path);
        }
    }
    let meta = EntryMeta {
        schema: SCHEMA_VERSION.to_string(),
        stdout: output.stdout,
        stderr: output.stderr,
        dep_target: Some(parsed.dep_target.clone().unwrap_or_else(|| parsed.output.clone())),
        out_dir_prefix: None,
        cargo_out_dir: None,
        outputs: stored_outputs,
    };
    let written = l1_write(root, &entry_key, &meta, &source_files)?;
    if let Some(ref s3) = remote {
        s3.schedule_upload(root, &entry_key, &meta, None);
    }
    record_stat(root, StatDelta::miss(written));
    Ok(ExecResult::Handled(0))
}

fn restore_ccpp_outputs(root: &Path, key: &str, meta: &EntryMeta, parsed: &CCppParsed) -> Result<u64> {
    let mut total = 0u64;
    let mut saw_obj = false;
    let mut saw_dep = false;
    for (idx, out) in meta.outputs.iter().enumerate() {
        let cached = entry_out_path(root, key, idx);
        match out.kind.as_str() {
            "obj" => {
                restore_clone_or_copy_atomic(&cached, Path::new(&parsed.output))?;
                total = total.saturating_add(out.size);
                saw_obj = true;
            }
            "dep" => {
                if let Some(dep_path) = &parsed.depfile {
                    let want_target = parsed.dep_target.as_deref().unwrap_or(&parsed.output);
                    if meta.dep_target.as_deref() == Some(want_target) {
                        restore_clone_or_copy_atomic(&cached, Path::new(dep_path))?;
                    } else {
                        let content = fs::read_to_string(&cached)?;
                        let rewritten = rewrite_depfile_target(&content, want_target);
                        atomic_write(Path::new(dep_path), rewritten.as_bytes())?;
                    }
                    total = total.saturating_add(out.size);
                }
                saw_dep = true;
            }
            _ => {}
        }
    }
    if !saw_obj || (parsed.depfile.is_some() && !saw_dep) {
        bail!("incomplete cached C/C++ entry");
    }
    Ok(total)
}

fn rewrite_depfile_target(content: &str, new_target: &str) -> String {
    if let Some(colon) = content.find(':') {
        format!("{new_target}{}", &content[colon..])
    } else {
        content.to_string()
    }
}

fn compute_ccpp_direct_key(compiler_id: &str, args: &[String], source_hash: &str, extra_hashes: &[(String, String)]) -> String {
    let mut h = FastCryptographic::new();
    h.update(SCHEMA_VERSION.as_bytes());
    h.update(b"\0ccpp-direct\0");
    h.update(compiler_id.as_bytes());
    h.update(b"\0");
    if let Ok(cwd) = std::env::current_dir() {
        h.update(cwd.to_string_lossy().as_bytes());
    }
    h.update(b"\0");
    for a in args {
        h.update(a.as_bytes());
        h.update(b"\0");
    }
    h.update(source_hash.as_bytes());
    h.update(b"\0");
    for (p, digest) in extra_hashes {
        h.update(p.as_bytes());
        h.update(b"=");
        h.update(digest.as_bytes());
        h.update(b"\0");
    }
    hex::encode(h.finalize().as_bytes())
}

fn compute_ccpp_entry_key(
    compiler_id: &str,
    compile_key_args: &[String],
    extra_hashes: &[(String, String)],
    pp_hash: &str,
) -> String {
    let mut h = FastCryptographic::new();
    h.update(SCHEMA_VERSION.as_bytes());
    h.update(b"\0ccpp-entry\0");
    h.update(compiler_id.as_bytes());
    h.update(b"\0");
    for a in compile_key_args {
        h.update(a.as_bytes());
        h.update(b"\0");
    }
    for (p, digest) in extra_hashes {
        h.update(p.as_bytes());
        h.update(b"=");
        h.update(digest.as_bytes());
        h.update(b"\0");
    }
    h.update(pp_hash.as_bytes());
    hex::encode(h.finalize().as_bytes())
}

fn save_ccpp_direct_manifest(root: &Path, direct_key: &str, entry_key: &str, depfile: &Path) -> Result<()> {
    let text = fs::read_to_string(depfile)?;
    let dep_paths = parse_make_depfile(&text);
    let mut deps = Vec::with_capacity(dep_paths.len());
    for dep in dep_paths {
        let p = Path::new(&dep);
        let Ok(meta) = fs::metadata(p) else { return Ok(()) };
        if !meta.is_file() {
            continue;
        }
        let digest = blake3_file(p)?;
        deps.push(DepFileRecord {
            path: dep,
            size: meta.len(),
            mtime_ns: mtime_ns(&meta),
            blake3: digest,
        });
    }
    let manifest = DirectManifest { entry_key: entry_key.to_string(), deps, env_deps: Vec::new() };
    let path = direct_path(root, direct_key);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    atomic_write(&path, &serde_json::to_vec(&manifest)?)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Rust (`rustc`) Caching via RUSTC_WRAPPER
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct RustcParsed {
    input: String,
    out_dir: String,
    crate_name: String,
    extra_filename: String,
    extern_files: Vec<(String, String)>,
    key_args: Vec<String>,
}

fn parse_rustc_args(args: &[String]) -> Option<RustcParsed> {
    let mut out_dir: Option<String> = None;
    let mut crate_name: Option<String> = None;
    let mut extra_filename = String::new();
    let mut inputs: Vec<String> = Vec::new();
    let mut extern_files: Vec<(String, String)> = Vec::new();
    let mut key_args: Vec<String> = Vec::new();
    let mut has_dep_info = false;
    let mut has_native_link = false;
    let mut crate_types: Vec<String> = Vec::new();

    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if a == "-"
            || a.starts_with('@')
            || matches!(a.as_str(), "--version" | "-V" | "-vV" | "-h" | "--help" | "--explain")
            || a == "--print"
            || a.starts_with("--print=")
            || a == "-o"
            || a.starts_with("-o=")
        {
            return None;
        }
        if a == "--out-dir" {
            out_dir = Some(args.get(i + 1)?.clone());
            i += 2;
            continue;
        }
        if let Some(rest) = a.strip_prefix("--out-dir=") {
            out_dir = Some(rest.to_string());
            i += 1;
            continue;
        }
        if a == "--crate-name" {
            let v = args.get(i + 1)?.clone();
            crate_name = Some(v.clone());
            key_args.push(a.clone());
            key_args.push(v);
            i += 2;
            continue;
        }
        if let Some(rest) = a.strip_prefix("--crate-name=") {
            crate_name = Some(rest.to_string());
            key_args.push(a.clone());
            i += 1;
            continue;
        }
        if a == "--crate-type" {
            let v = args.get(i + 1)?.clone();
            crate_types.push(v.clone());
            key_args.push(a.clone());
            key_args.push(v);
            i += 2;
            continue;
        }
        if let Some(rest) = a.strip_prefix("--crate-type=") {
            crate_types.push(rest.to_string());
            key_args.push(a.clone());
            i += 1;
            continue;
        }
        if a == "--emit" {
            let v = args.get(i + 1)?;
            if v.split(',').any(|e| e == "dep-info" || e.starts_with("dep-info=")) {
                has_dep_info = true;
            }
            key_args.push(a.clone());
            key_args.push(v.clone());
            i += 2;
            continue;
        }
        if let Some(rest) = a.strip_prefix("--emit=") {
            if rest.split(',').any(|e| e == "dep-info" || e.starts_with("dep-info=")) {
                has_dep_info = true;
            }
            key_args.push(a.clone());
            i += 1;
            continue;
        }
        if a == "-C" {
            let v = args.get(i + 1)?;
            if v.starts_with("incremental=") {
                return None;
            }
            if let Some(ef) = v.strip_prefix("extra-filename=") {
                extra_filename = ef.to_string();
            }
            key_args.push(a.clone());
            key_args.push(v.clone());
            i += 2;
            continue;
        }
        if let Some(rest) = a.strip_prefix("-C") {
            if rest.starts_with("incremental=") {
                return None;
            }
            if let Some(ef) = rest.strip_prefix("extra-filename=") {
                extra_filename = ef.to_string();
            }
            key_args.push(a.clone());
            i += 1;
            continue;
        }
        if a == "--extern" {
            let v = args.get(i + 1)?;
            if let Some((name, path)) = v.split_once('=') {
                extern_files.push((name.to_string(), path.to_string()));
                key_args.push(format!("--extern={name}"));
            } else {
                key_args.push(a.clone());
                key_args.push(v.clone());
            }
            i += 2;
            continue;
        }
        if let Some(rest) = a.strip_prefix("--extern=") {
            if let Some((name, path)) = rest.split_once('=') {
                extern_files.push((name.to_string(), path.to_string()));
                key_args.push(format!("--extern={name}"));
            } else {
                key_args.push(a.clone());
            }
            i += 1;
            continue;
        }
        if a == "-l" {
            has_native_link = true;
            let v = args.get(i + 1)?;
            key_args.push(a.clone());
            key_args.push(v.clone());
            i += 2;
            continue;
        }
        if a.starts_with("-l") {
            has_native_link = true;
            key_args.push(a.clone());
            i += 1;
            continue;
        }
        if matches!(a.as_str(), "-L" | "--cfg" | "--check-cfg" | "--edition" | "--target" | "--cap-lints" | "--error-format" | "--json" | "-A" | "-W" | "-D" | "-F" | "-Z" | "--remap-path-prefix") {
            let v = args.get(i + 1)?;
            // Strip search path prefixes from `-L dependency=...` so cross-target-dir hits work.
            if a != "-L" {
                key_args.push(a.clone());
                key_args.push(v.clone());
            }
            i += 2;
            continue;
        }
        if a.starts_with('-') {
            if !a.starts_with("-L") {
                key_args.push(a.clone());
            }
            i += 1;
            continue;
        }
        if a.ends_with(".rs") {
            inputs.push(a.clone());
            i += 1;
            continue;
        }
        return None;
    }

    if !has_dep_info || inputs.len() != 1 {
        return None;
    }
    // Cache library / proc-macro / staticlib / cdylib / dylib crates; pass through `bin` crates
    // (especially build scripts and linked binaries with native -l deps).
    let is_cacheable_type = !crate_types.is_empty()
        && crate_types.iter().all(|t| matches!(t.as_str(), "lib" | "rlib" | "proc-macro" | "staticlib" | "cdylib" | "dylib"));
    if !is_cacheable_type || has_native_link {
        return None;
    }
    let out_dir = out_dir?;
    let crate_name = crate_name?;
    let input = inputs.into_iter().next()?;
    Some(RustcParsed { input, out_dir, crate_name, extra_filename, extern_files, key_args })
}

fn exec_rustc(root: &Path, compiler: &str, args: &[String]) -> Result<ExecResult> {
    let Some(parsed) = parse_rustc_args(args) else {
        return Ok(ExecResult::Passthrough);
    };
    let rustc_id = compiler_identity(root, compiler, &["-vV"])?;
    let input_hash = blake3_file(Path::new(&parsed.input))?;
    let mut extern_hashes = Vec::with_capacity(parsed.extern_files.len());
    for (name, path) in &parsed.extern_files {
        let p = Path::new(path);
        if !p.is_file() {
            return Ok(ExecResult::Passthrough);
        }
        extern_hashes.push((name.clone(), blake3_file(p)?));
    }
    extern_hashes.sort();
    let cur_out_dir = std::env::var("OUT_DIR").ok().filter(|s| !s.is_empty());
    let base_key = compute_rustc_direct_key(&rustc_id, &parsed.key_args, &input_hash, &extern_hashes, cur_out_dir.as_deref());
    let remote = RemoteS3::from_env(root);

    // 1. Direct Mode lookup (verifies every .d file & # env-dep:VAR=VAL), with L2 fallback.
    let mut direct_hit = check_direct_manifest(root, &base_key, cur_out_dir.as_deref());
    if direct_hit.is_none() {
        if let Some(ref s3) = remote {
            if s3.fetch_direct_manifest(root, &base_key) {
                direct_hit = check_direct_manifest(root, &base_key, cur_out_dir.as_deref());
            }
        }
    }
    if let Some(entry_key) = direct_hit {
        if let Some(meta) = l1_read(root, &entry_key) {
            let restored = restore_rustc_outputs(root, &entry_key, &meta, Path::new(&parsed.out_dir), cur_out_dir.as_deref())?;
            replay_stdio(&meta);
            record_stat(root, StatDelta::l1_hit(true, restored));
            return Ok(ExecResult::Handled(0));
        }
        if let Some(ref s3) = remote {
            if let Some(meta) = s3.fetch_into_l1(root, &entry_key) {
                let restored = restore_rustc_outputs(root, &entry_key, &meta, Path::new(&parsed.out_dir), cur_out_dir.as_deref())?;
                replay_stdio(&meta);
                record_stat(root, StatDelta::l2_hit(restored));
                return Ok(ExecResult::Handled(0));
            }
        }
    }

    // 2. Miss: invoke real rustc.
    let output = Command::new(compiler).args(args).stdin(Stdio::null()).output().context("run rustc")?;
    let _ = std::io::stdout().write_all(&output.stdout);
    let _ = std::io::stderr().write_all(&output.stderr);
    let code = output.status.code().unwrap_or(1);
    if code != 0 {
        return Ok(ExecResult::Handled(code));
    }

    // Locate the dep-info file emitted by rustc in --out-dir.
    let dep_name = format!("{}{}.d", parsed.crate_name, parsed.extra_filename);
    let dep_path = Path::new(&parsed.out_dir).join(&dep_name);
    if !dep_path.is_file() {
        return Ok(ExecResult::Handled(0));
    }
    let dep_text = fs::read_to_string(&dep_path)?;
    let (dep_files, raw_env_deps) = parse_rustc_dep_info(&dep_text);
    // OUT_DIR contents are hashed in base_key and normalized in dep_records, so drop the literal path.
    let env_deps: Vec<(String, Option<String>)> = raw_env_deps.into_iter().filter(|(k, _)| k != "OUT_DIR").collect();
    let out_dir_slash = cur_out_dir.as_deref().map(|d| format!("{}/", d.trim_end_matches('/')));
    let mut dep_records = Vec::with_capacity(dep_files.len());
    for f in dep_files {
        let p = Path::new(&f);
        let Ok(m) = fs::metadata(p) else { return Ok(ExecResult::Handled(0)) };
        if !m.is_file() {
            continue;
        }
        let digest = blake3_file(p)?;
        let norm_path = if let Some(ref prefix) = out_dir_slash {
            if let Some(rel) = f.strip_prefix(prefix.as_str()) {
                format!("$OUT_DIR/{rel}")
            } else {
                f
            }
        } else {
            f
        };
        dep_records.push(DepFileRecord { path: norm_path, size: m.len(), mtime_ns: mtime_ns(&m), blake3: digest });
    }
    dep_records.sort_by(|a, b| a.path.cmp(&b.path));

    // Compute exact entry key from base_key + all dep_records + env_deps.
    let entry_key = compute_rustc_entry_key(&base_key, &dep_records, &env_deps);

    // Collect all output artifacts produced for this crate in --out-dir.
    let emitted = collect_rustc_outputs(Path::new(&parsed.out_dir), &parsed.crate_name, &parsed.extra_filename)?;
    if emitted.is_empty() {
        return Ok(ExecResult::Handled(0));
    }
    let mut stored_outputs = Vec::with_capacity(emitted.len());
    for p in &emitted {
        let name = p.file_name().and_then(|s| s.to_str()).unwrap_or_default().to_string();
        let m = fs::metadata(p)?;
        let kind = if name.ends_with(".d") { "dep" } else { "artifact" };
        stored_outputs.push(StoredOutput {
            kind: kind.to_string(),
            name,
            size: m.len(),
            blake3: blake3_file(p)?,
            executable: (m.permissions().mode() & 0o111) != 0,
        });
    }
    let meta = EntryMeta {
        schema: SCHEMA_VERSION.to_string(),
        stdout: output.stdout,
        stderr: output.stderr,
        dep_target: None,
        out_dir_prefix: Some(parsed.out_dir.clone()),
        cargo_out_dir: cur_out_dir,
        outputs: stored_outputs,
    };
    let written = l1_write(root, &entry_key, &meta, &emitted)?;
    let manifest = DirectManifest { entry_key: entry_key.clone(), deps: dep_records, env_deps };
    let dpath = direct_path(root, &base_key);
    if let Some(parent) = dpath.parent() {
        fs::create_dir_all(parent)?;
    }
    atomic_write(&dpath, &serde_json::to_vec(&manifest)?)?;
    if let Some(ref s3) = remote {
        s3.schedule_upload(root, &entry_key, &meta, Some((&base_key, &manifest)));
    }
    record_stat(root, StatDelta::miss(written));
    Ok(ExecResult::Handled(0))
}

fn collect_rustc_outputs(out_dir: &Path, crate_name: &str, extra: &str) -> Result<Vec<PathBuf>> {
    let prefixes = [format!("{crate_name}{extra}."), format!("lib{crate_name}{extra}.")];
    let mut found = Vec::new();
    for entry in fs::read_dir(out_dir)?.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if prefixes.iter().any(|p| name.starts_with(p)) {
            found.push(path);
        }
    }
    found.sort();
    Ok(found)
}

fn restore_rustc_outputs(
    root: &Path,
    key: &str,
    meta: &EntryMeta,
    out_dir: &Path,
    cur_cargo_out_dir: Option<&str>,
) -> Result<u64> {
    fs::create_dir_all(out_dir)?;
    let mut total = 0u64;
    let out_dir_str = out_dir.to_string_lossy();
    for (idx, out) in meta.outputs.iter().enumerate() {
        let cached = entry_out_path(root, key, idx);
        let dst = out_dir.join(&out.name);
        let need_out_rewrite = meta.out_dir_prefix.as_deref() != Some(out_dir_str.as_ref());
        let need_cargo_out_rewrite =
            meta.cargo_out_dir.is_some() && cur_cargo_out_dir.is_some() && meta.cargo_out_dir.as_deref() != cur_cargo_out_dir;
        if out.kind == "dep" && (need_out_rewrite || need_cargo_out_rewrite) {
            let mut text = fs::read_to_string(&cached)?;
            if need_out_rewrite {
                if let Some(old) = &meta.out_dir_prefix {
                    text = text.replace(old, &out_dir_str);
                }
            }
            if need_cargo_out_rewrite {
                if let (Some(old), Some(cur)) = (&meta.cargo_out_dir, cur_cargo_out_dir) {
                    text = text.replace(old, cur);
                }
            }
            atomic_write(&dst, text.as_bytes())?;
        } else {
            restore_clone_or_copy_atomic(&cached, &dst)?;
        }
        if out.executable {
            let _ = fs::set_permissions(&dst, fs::Permissions::from_mode(0o755));
        }
        total = total.saturating_add(out.size);
    }
    Ok(total)
}

fn compute_rustc_direct_key(
    rustc_id: &str,
    key_args: &[String],
    input_hash: &str,
    extern_hashes: &[(String, String)],
    cargo_out_dir: Option<&str>,
) -> String {
    let mut h = FastCryptographic::new();
    h.update(SCHEMA_VERSION.as_bytes());
    h.update(b"\0rustc-direct\0");
    h.update(rustc_id.as_bytes());
    h.update(b"\0");
    for a in key_args {
        h.update(a.as_bytes());
        h.update(b"\0");
    }
    h.update(input_hash.as_bytes());
    h.update(b"\0");
    for (name, digest) in extern_hashes {
        h.update(name.as_bytes());
        h.update(b"=");
        h.update(digest.as_bytes());
        h.update(b"\0");
    }
    // Include Cargo build-defining environment variables (excluding literal OUT_DIR path,
    // whose generated file tree is content-hashed below for cross-target-dir/worktree hits).
    let mut env_pairs: Vec<(String, String)> = std::env::vars()
        .filter(|(k, _)| {
            k.starts_with("CARGO_PKG_")
                || k.starts_with("CARGO_FEATURE_")
                || k.starts_with("CARGO_CFG_")
                || matches!(
                    k.as_str(),
                    "CARGO_CRATE_NAME" | "OPT_LEVEL" | "DEBUG" | "TARGET" | "HOST" | "PROFILE"
                )
        })
        .collect();
    env_pairs.sort();
    for (k, v) in env_pairs {
        h.update(k.as_bytes());
        h.update(b"=");
        h.update(v.as_bytes());
        h.update(b"\0");
    }
    if let Some(dir) = cargo_out_dir {
        hash_out_dir_tree(&mut h, Path::new(dir));
    }
    hex::encode(h.finalize().as_bytes())
}

fn hash_out_dir_tree(h: &mut FastCryptographic, dir: &Path) {
    if !dir.is_dir() {
        return;
    }
    let mut files = Vec::new();
    collect_files_sorted(dir, dir, &mut files);
    files.sort();
    h.update(b"OUT_DIR_TREE\0");
    for (rel, full) in files {
        h.update(rel.as_bytes());
        h.update(b"=");
        if let Ok(digest) = blake3_file(&full) {
            h.update(digest.as_bytes());
        }
        h.update(b"\0");
    }
}

fn collect_files_sorted(root: &Path, cur: &Path, out: &mut Vec<(String, PathBuf)>) {
    let Ok(rd) = fs::read_dir(cur) else { return };
    for entry in rd.flatten() {
        let p = entry.path();
        if p.is_dir() {
            collect_files_sorted(root, &p, out);
        } else if p.is_file() {
            if let Ok(rel) = p.strip_prefix(root) {
                out.push((rel.to_string_lossy().into_owned(), p));
            }
        }
    }
}

fn compute_rustc_entry_key(base_key: &str, deps: &[DepFileRecord], env_deps: &[(String, Option<String>)]) -> String {
    let mut h = FastCryptographic::new();
    h.update(SCHEMA_VERSION.as_bytes());
    h.update(b"\0rustc-entry\0");
    h.update(base_key.as_bytes());
    h.update(b"\0");
    for d in deps {
        h.update(d.path.as_bytes());
        h.update(b"=");
        h.update(d.blake3.as_bytes());
        h.update(b"\0");
    }
    for (k, v) in env_deps {
        h.update(k.as_bytes());
        h.update(b"=");
        if let Some(val) = v {
            h.update(b"1:");
            h.update(val.as_bytes());
        } else {
            h.update(b"0");
        }
        h.update(b"\0");
    }
    hex::encode(h.finalize().as_bytes())
}

// ---------------------------------------------------------------------------
// Direct Mode Verification & Depfile Parsers
// ---------------------------------------------------------------------------

fn check_direct_manifest(root: &Path, direct_key: &str, cur_out_dir: Option<&str>) -> Option<String> {
    let bytes = fs::read(direct_path(root, direct_key)).ok()?;
    let manifest: DirectManifest = serde_json::from_slice(&bytes).ok()?;
    for (k, expected) in &manifest.env_deps {
        let actual = std::env::var(k).ok();
        if actual.as_deref() != expected.as_deref() {
            return None;
        }
    }
    for dep in &manifest.deps {
        let resolved: PathBuf = if let Some(rel) = dep.path.strip_prefix("$OUT_DIR/") {
            let dir = cur_out_dir?;
            Path::new(dir).join(rel)
        } else {
            PathBuf::from(&dep.path)
        };
        let meta = fs::metadata(&resolved).ok()?;
        if !meta.is_file() || meta.len() != dep.size {
            return None;
        }
        if mtime_ns(&meta) != dep.mtime_ns {
            let actual = blake3_file(&resolved).ok()?;
            if actual != dep.blake3 {
                return None;
            }
        }
    }
    Some(manifest.entry_key)
}

/// Parse Makefile-style `.d` dependency files (`target: dep1 dep2 \\\n  dep3`).
fn parse_make_depfile(text: &str) -> Vec<String> {
    let joined = text.replace("\\\r\n", " ").replace("\\\n", " ");
    let mut seen = BTreeSet::new();
    for line in joined.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Some((_, rhs)) = trimmed.split_once(':') else { continue };
        for token in split_escaped_spaces(rhs) {
            if !token.is_empty() {
                seen.insert(token);
            }
        }
    }
    seen.into_iter().collect()
}

/// Parse rustc `--emit=dep-info` `.d` files: returns `(dep_file_paths, env_deps)`.
fn parse_rustc_dep_info(text: &str) -> (Vec<String>, Vec<(String, Option<String>)>) {
    let mut files = BTreeSet::new();
    let mut env_deps: BTreeMap<String, Option<String>> = BTreeMap::new();
    let joined = text.replace("\\\r\n", " ").replace("\\\n", " ");
    for line in joined.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("# env-dep:") {
            if let Some((k, v)) = rest.split_once('=') {
                env_deps.insert(k.to_string(), Some(v.to_string()));
            } else {
                env_deps.insert(rest.to_string(), std::env::var(rest).ok());
            }
            continue;
        }
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Some((_, rhs)) = trimmed.split_once(':') else { continue };
        for token in split_escaped_spaces(rhs) {
            if !token.is_empty() {
                files.insert(token);
            }
        }
    }
    (files.into_iter().collect(), env_deps.into_iter().collect())
}

fn split_escaped_spaces(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' {
            if let Some(&next) = chars.peek() {
                if next == ' ' || next == '\\' {
                    cur.push(next);
                    let _ = chars.next();
                    continue;
                }
            }
            cur.push(c);
        } else if c.is_ascii_whitespace() {
            if !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
            }
        } else {
            cur.push(c);
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

// ---------------------------------------------------------------------------
// Low-level Helpers (identity, hashing, atomic zero-copy clone)
// ---------------------------------------------------------------------------

fn compiler_identity(root: &Path, compiler: &str, version_args: &[&str]) -> Result<String> {
    let resolved = resolve_on_path(compiler).unwrap_or_else(|| PathBuf::from(compiler));
    let meta = fs::metadata(&resolved).with_context(|| format!("stat compiler {}", resolved.display()))?;
    let mut h = FastCryptographic::new();
    // Mix both the caller's command path (preserves multicall/rustup symlink identity) and target metadata.
    h.update(compiler.as_bytes());
    h.update(b"\0");
    h.update(resolved.to_string_lossy().as_bytes());
    h.update(&meta.len().to_le_bytes());
    h.update(&mtime_ns(&meta).to_le_bytes());
    for a in version_args {
        h.update(a.as_bytes());
    }
    let id_key = hex::encode(h.finalize().as_bytes());
    let id_path = root.join("compiler-id").join(format!("{id_key}.txt"));
    if let Ok(cached) = fs::read_to_string(&id_path) {
        if !cached.is_empty() {
            return Ok(cached);
        }
    }
    // Execute `compiler` (not canonicalized `resolved`) so multicall wrappers like rustup keep argv0.
    let out = Command::new(compiler).args(version_args).stdin(Stdio::null()).output()?;
    if !out.status.success() {
        bail!("compiler version command failed");
    }
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if let Some(parent) = id_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let _ = atomic_write(&id_path, text.as_bytes());
    Ok(text)
}

fn resolve_on_path(program: &str) -> Option<PathBuf> {
    let p = Path::new(program);
    if p.components().count() > 1 {
        return fs::canonicalize(p).ok().or_else(|| Some(p.to_path_buf()));
    }
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let cand = dir.join(program);
        if cand.is_file() {
            return fs::canonicalize(&cand).ok().or(Some(cand));
        }
    }
    None
}

fn hash_extra_files(paths: &[String]) -> Result<Vec<(String, String)>> {
    let mut out = Vec::with_capacity(paths.len());
    for p in paths {
        let path = Path::new(p);
        if !path.is_file() {
            bail!("extra input file missing: {p}");
        }
        out.push((p.clone(), blake3_file(path)?));
    }
    out.sort();
    Ok(out)
}

fn blake3_bytes(data: &[u8]) -> String {
    hex::encode(<FastCryptographic as PurposeHasher>::hash(data))
}

fn blake3_file(path: &Path) -> Result<String> {
    let mut f = File::open(path).with_context(|| format!("open {}", path.display()))?;
    let mut hasher = FastCryptographic::new();
    let mut buf = vec![0u8; HASH_BUF_BYTES];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize().as_bytes()))
}

fn mtime_ns(meta: &fs::Metadata) -> i128 {
    i128::from(meta.mtime()) * 1_000_000_000 + i128::from(meta.mtime_nsec())
}

fn touch_now(path: &Path) -> Result<()> {
    let f = fs::OpenOptions::new().write(true).open(path)?;
    f.set_modified(SystemTime::now())?;
    Ok(())
}

fn replay_stdio(meta: &EntryMeta) {
    if !meta.stdout.is_empty() {
        let _ = std::io::stdout().write_all(&meta.stdout);
    }
    if !meta.stderr.is_empty() {
        let _ = std::io::stderr().write_all(&meta.stderr);
    }
}

fn tmp_path_next_to(dst: &Path) -> PathBuf {
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let name = dst.file_name().and_then(|s| s.to_str()).unwrap_or("file");
    dst.with_file_name(format!(".tmp.{name}.{pid}.{seq}"))
}

fn atomic_write(dst: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = dst.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    let tmp = tmp_path_next_to(dst);
    let res = (|| -> Result<()> {
        let mut f = fs::OpenOptions::new().write(true).create_new(true).mode(0o644).open(&tmp)?;
        f.write_all(bytes)?;
        drop(f);
        fs::rename(&tmp, dst)?;
        Ok(())
    })();
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res
}

fn clone_or_copy_atomic(src: &Path, dst: &Path) -> Result<()> {
    clone_or_copy_atomic_impl(src, dst, false)
}

fn restore_clone_or_copy_atomic(src: &Path, dst: &Path) -> Result<()> {
    clone_or_copy_atomic_impl(src, dst, true)
}

fn clone_or_copy_atomic_impl(src: &Path, dst: &Path, refresh_mtime: bool) -> Result<()> {
    if let Some(parent) = dst.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    let tmp = tmp_path_next_to(dst);
    let res = (|| -> Result<()> {
        #[cfg(target_os = "macos")]
        {
            if crate::sys::apfs_clone(src, &tmp).is_err() {
                fs::copy(src, &tmp)?;
            }
        }
        #[cfg(target_os = "linux")]
        {
            let src_f = File::open(src)?;
            let dst_f = fs::OpenOptions::new().write(true).create_new(true).mode(0o644).open(&tmp)?;
            let cloned = matches!(
                layr_fs_unix::clone_contents(&src_f, &dst_f),
                Ok(layr_fs_core::Attempt::Applied(()))
            );
            drop(dst_f);
            drop(src_f);
            if !cloned {
                fs::copy(src, &tmp)?;
            }
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            fs::copy(src, &tmp)?;
        }
        if refresh_mtime {
            // A compiler wrapper's restored outputs must carry mtime = now (as
            // a real compile or sccache produces), never the cache entry's old
            // mtime preserved by APFS clonefile. Stamp before rename so build
            // tools like Ninja never observe an old-mtime output.
            touch_now(&tmp)?;
        }
        fs::rename(&tmp, dst)?;
        Ok(())
    })();
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_compilers_and_passthroughs() {
        assert_eq!(detect_compiler("/usr/bin/clang++"), CompilerKind::CCpp);
        assert_eq!(detect_compiler("x86_64-linux-gnu-gcc"), CompilerKind::CCpp);
        assert_eq!(detect_compiler("rustc"), CompilerKind::Rustc);
        assert_eq!(detect_compiler("ld64.lld"), CompilerKind::Unknown);

        // Link command (no -c) must pass through.
        assert!(parse_ccpp_args(&["foo.o".into(), "-o".into(), "app".into()]).is_none());
        // Preprocessor-only must pass through.
        assert!(parse_ccpp_args(&["-E".into(), "-c".into(), "foo.c".into(), "-o".into(), "foo.i".into()]).is_none());
        // Clang modules must pass through.
        assert!(parse_ccpp_args(&["-fmodules".into(), "-c".into(), "foo.cc".into(), "-o".into(), "foo.o".into()]).is_none());
        // Normal C++ compile parses cleanly.
        let p = parse_ccpp_args(&[
            "-O2".into(),
            "-MMD".into(),
            "-MF".into(),
            "obj/a.o.d".into(),
            "-fprofile-use=pgo.profdata".into(),
            "-c".into(),
            "src/a.cc".into(),
            "-o".into(),
            "obj/a.o".into(),
        ])
        .unwrap();
        assert_eq!(p.input, "src/a.cc");
        assert_eq!(p.output, "obj/a.o");
        assert_eq!(p.depfile.as_deref(), Some("obj/a.o.d"));
        assert_eq!(p.extra_files, vec!["pgo.profdata".to_string()]);
    }

    #[test]
    fn parses_make_and_rustc_depfiles() {
        let mk = "obj/a.o: src/a.cc include/h1.h \\\n  include/my\\ header.h\n";
        let deps = parse_make_depfile(mk);
        assert!(deps.contains(&"src/a.cc".to_string()));
        assert!(deps.contains(&"include/h1.h".to_string()));
        assert!(deps.contains(&"include/my header.h".to_string()));
        assert_eq!(rewrite_depfile_target("old/a.o: foo.c\n", "new/a.o"), "new/a.o: foo.c\n");

        let rs = "out/libfoo.rlib: src/lib.rs src/mod.rs\n# env-dep:FOO_KEY=bar\n";
        let (rdeps, renvs) = parse_rustc_dep_info(rs);
        assert!(rdeps.contains(&"src/lib.rs".to_string()));
        assert!(rdeps.contains(&"src/mod.rs".to_string()));
        assert_eq!(renvs, vec![("FOO_KEY".to_string(), Some("bar".to_string()))]);
    }

    #[test]
    fn bundle_roundtrip_and_corruption_rejected() {
        let payload = b"ELF-mock-object-bytes-1234567890".to_vec();
        let meta = EntryMeta {
            schema: SCHEMA_VERSION.to_string(),
            stdout: Vec::new(),
            stderr: b"warning: test\n".to_vec(),
            dep_target: Some("a.o".to_string()),
            out_dir_prefix: None,
            cargo_out_dir: None,
            outputs: vec![StoredOutput {
                kind: "obj".to_string(),
                name: "obj".to_string(),
                size: payload.len() as u64,
                blake3: blake3_bytes(&payload),
                executable: false,
            }],
        };
        let frame = encode_bundle(&meta, &[payload.clone()]).unwrap();
        let (dec_meta, dec_payloads) = decode_bundle(&frame).unwrap();
        assert_eq!(dec_meta.stderr, meta.stderr);
        assert_eq!(dec_payloads, vec![payload]);

        let mut bad = frame;
        if let Some(last) = bad.last_mut() {
            *last ^= 0xff;
        }
        assert!(decode_bundle(&bad).is_err());
    }

    #[test]
    fn local_cc_compile_hit_invalidation_and_gc() {
        let Some(cc) = resolve_on_path("cc").or_else(|| resolve_on_path("clang")) else {
            return;
        };
        let dir = std::env::temp_dir().join(format!("layr-bc-test-{}", crate::ids::new_id()));
        let cache = dir.join("cache");
        let work = dir.join("work");
        fs::create_dir_all(&work).unwrap();
        fs::write(work.join("val.h"), "#define VAL 41\n").unwrap();
        fs::write(work.join("a.c"), "#include \"val.h\"\nint f(void) { return VAL + 1; }\n").unwrap();

        let cc_str = cc.to_string_lossy().into_owned();
        let make_args = |obj: &str, dep: &str| -> Vec<String> {
            vec![
                "-O2".into(),
                "-MMD".into(),
                "-MF".into(),
                work.join(dep).to_string_lossy().into_owned(),
                "-c".into(),
                work.join("a.c").to_string_lossy().into_owned(),
                "-o".into(),
                work.join(obj).to_string_lossy().into_owned(),
            ]
        };

        // 1. Cold miss.
        let r1 = exec_ccpp(&cache, &cc_str, &make_args("a1.o", "a1.o.d")).unwrap();
        assert!(matches!(r1, ExecResult::Handled(0)));
        assert!(work.join("a1.o").is_file());
        assert!(work.join("a1.o.d").is_file());

        // 2. Direct hit (exact same args & inputs).
        let _ = fs::remove_file(work.join("a1.o"));
        let r2 = exec_ccpp(&cache, &cc_str, &make_args("a1.o", "a1.o.d")).unwrap();
        assert!(matches!(r2, ExecResult::Handled(0)));
        assert!(work.join("a1.o").is_file());

        // 3. Preprocessor hit for a different output path (rewrites depfile target).
        let r3 = exec_ccpp(&cache, &cc_str, &make_args("a2.o", "a2.o.d")).unwrap();
        assert!(matches!(r3, ExecResult::Handled(0)));
        assert!(work.join("a2.o").is_file());
        let d2 = fs::read_to_string(work.join("a2.o.d")).unwrap();
        assert!(d2.contains("a2.o:"), "depfile target should be rewritten: {d2}");

        // 4. Header edit invalidates cache cleanly.
        fs::write(work.join("val.h"), "#define VAL 99\n").unwrap();
        let r4 = exec_ccpp(&cache, &cc_str, &make_args("a1.o", "a1.o.d")).unwrap();
        assert!(matches!(r4, ExecResult::Handled(0)));

        let stats: Stats = serde_json::from_slice(&fs::read(cache.join("stats.json")).unwrap()).unwrap();
        assert_eq!(stats.misses, 2, "expected 2 misses (cold + header change), got {stats:?}");
        assert_eq!(stats.l1_hits, 2, "expected 2 L1 hits (direct + preprocessor), got {stats:?}");
        assert_eq!(stats.direct_hits, 1, "expected 1 direct hit, got {stats:?}");

        // 5. GC trims to limit.
        let gc = run_gc(&cache, Some(1)).unwrap();
        assert!(gc.removed >= 1);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn local_rustc_rlib_hit_and_invalidation() {
        if resolve_on_path("rustc").is_none() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("layr-bc-rustc-{}", crate::ids::new_id()));
        let cache = dir.join("cache");
        let work = dir.join("work");
        let out1 = dir.join("out1");
        let out2 = dir.join("out2");
        fs::create_dir_all(&work).unwrap();
        fs::create_dir_all(&out1).unwrap();
        fs::create_dir_all(&out2).unwrap();
        fs::write(work.join("lib.rs"), "pub fn answer() -> u32 { 42 }\n").unwrap();

        let rustc_str = "rustc".to_string();
        let make_args = |out_dir: &Path| -> Vec<String> {
            vec![
                "--crate-name".into(),
                "sample_crate".into(),
                "--edition=2021".into(),
                "--crate-type".into(),
                "rlib".into(),
                "--emit=dep-info,metadata,link".into(),
                "-C".into(),
                "extra-filename=-abc123".into(),
                "--out-dir".into(),
                out_dir.to_string_lossy().into_owned(),
                work.join("lib.rs").to_string_lossy().into_owned(),
            ]
        };

        // 1. Cold miss.
        let r1 = exec_rustc(&cache, &rustc_str, &make_args(&out1)).unwrap();
        assert!(matches!(r1, ExecResult::Handled(0)));
        assert!(out1.join("libsample_crate-abc123.rlib").is_file());
        assert!(out1.join("sample_crate-abc123.d").is_file());

        // 2. Direct hit into a brand-new --out-dir!
        let r2 = exec_rustc(&cache, &rustc_str, &make_args(&out2)).unwrap();
        assert!(matches!(r2, ExecResult::Handled(0)));
        assert!(out2.join("libsample_crate-abc123.rlib").is_file());
        let d2 = fs::read_to_string(out2.join("sample_crate-abc123.d")).unwrap();
        assert!(d2.contains(&out2.to_string_lossy().to_string()));

        // 3. Source edit invalidates cache cleanly.
        fs::write(work.join("lib.rs"), "pub fn answer() -> u32 { 100 }\n").unwrap();
        let r3 = exec_rustc(&cache, &rustc_str, &make_args(&out1)).unwrap();
        assert!(matches!(r3, ExecResult::Handled(0)));

        let stats: Stats = serde_json::from_slice(&fs::read(cache.join("stats.json")).unwrap()).unwrap();
        assert_eq!(stats.misses, 2, "{stats:?}");
        assert_eq!(stats.l1_hits, 1, "{stats:?}");
        assert_eq!(stats.direct_hits, 1, "{stats:?}");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ccpp_cache_hit_stamps_fresh_mtime_on_obj_and_depfile() {
        let cc = resolve_on_path("clang").or_else(|| resolve_on_path("cc"));
        let Some(cc) = cc else { return };
        let dir = std::env::temp_dir().join(format!("layr-bc-mtime-{}", crate::ids::new_id()));
        let cache = dir.join("cache");
        let work = dir.join("work");
        fs::create_dir_all(&work).unwrap();
        let src = work.join("a.c");
        let obj = work.join("a.o");
        let dep = work.join("a.o.d");
        fs::write(&src, "int f(void) { return 7; }\n").unwrap();

        let cc_str = cc.to_string_lossy().into_owned();
        let args = vec![
            "-O2".into(),
            "-MD".into(),
            "-MF".into(),
            dep.to_string_lossy().into_owned(),
            "-c".into(),
            src.to_string_lossy().into_owned(),
            "-o".into(),
            obj.to_string_lossy().into_owned(),
        ];

        // 1. Cold miss populates the L1 cache.
        let r1 = exec_ccpp(&cache, &cc_str, &args).unwrap();
        assert!(matches!(r1, ExecResult::Handled(0)));
        assert!(obj.is_file() && dep.is_file());

        // 2. Backdate every cached output file by 1 hour so APFS clonefile
        // would preserve an old mtime if restore forgot to stamp now.
        let old_time = SystemTime::now() - Duration::from_secs(3600);
        let mut backdated = 0usize;
        fn walk_backdate(root: &Path, t: SystemTime, count: &mut usize) {
            if let Ok(rd) = fs::read_dir(root) {
                for ent in rd.flatten() {
                    let p = ent.path();
                    if p.is_dir() {
                        walk_backdate(&p, t, count);
                    } else if p.is_file() {
                        if let Ok(f) = fs::OpenOptions::new().write(true).open(&p) {
                            let _ = f.set_modified(t);
                            *count += 1;
                        }
                    }
                }
            }
        }
        walk_backdate(&cache.join("entries"), old_time, &mut backdated);
        assert!(backdated >= 2, "expected cached obj + dep files, backdated {backdated}");

        // 3. Touch the source file to now (simulating fork-checkout / edit-revert),
        // wait briefly, then re-run (must be a cache hit with mtime >= src mtime).
        touch_now(&src).unwrap();
        let src_mtime = mtime_ns(&fs::metadata(&src).unwrap());
        std::thread::sleep(Duration::from_millis(20));

        let r2 = exec_ccpp(&cache, &cc_str, &args).unwrap();
        assert!(matches!(r2, ExecResult::Handled(0)));

        let stats: Stats = serde_json::from_slice(&fs::read(cache.join("stats.json")).unwrap()).unwrap();
        assert_eq!(stats.misses, 1, "expected 1 miss, got {stats:?}");
        assert_eq!(stats.l1_hits, 1, "expected 1 L1 hit, got {stats:?}");

        let obj_mtime = mtime_ns(&fs::metadata(&obj).unwrap());
        let dep_mtime = mtime_ns(&fs::metadata(&dep).unwrap());
        assert!(
            obj_mtime >= src_mtime,
            "restored .o mtime ({obj_mtime}) must be >= touched source mtime ({src_mtime})"
        );
        assert!(
            dep_mtime >= src_mtime,
            "restored .d mtime ({dep_mtime}) must be >= touched source mtime ({src_mtime})"
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
