//! Optional compact C/C++ compiler action cache (`layr-cc` multicall wrapper, ADR-0006).
//!
//! Strictly scoped to cacheable single-file C/C++ compilations (`clang`, `clang++`, `cc`,
//! `c++`, `gcc`, `g++` with `-c` and `-o <out>`). Everything else — including linking,
//! multi-file invocations, and all Rust (`rustc`/`cargo`) commands — passes through
//! transparently to the real tool.

use anyhow::{anyhow, bail, Context, Result};
use layr_core::{now_unix, ProjectDb};
use layr_objects::{ObjectId, ObjectPool};
use rusqlite::params;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, OnceLock};
use std::time::UNIX_EPOCH;

const ARTIFACT_MAGIC: &[u8; 4] = b"LCC1";
const STATS_FILE_NAME: &str = "action_cache_stats.json";

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
struct PersistedCounters {
    hits: u64,
    misses: u64,
    passthroughs: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ActionCacheStats {
    pub hits: u64,
    pub misses: u64,
    pub passthroughs: u64,
    pub stored_entries: usize,
    pub stored_bytes: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ActionExecOutcome {
    Hit { key: String, object_id: ObjectId },
    Miss { key: String, object_id: ObjectId, exit_code: i32 },
    Passthrough { exit_code: i32 },
}

impl ActionExecOutcome {
    pub fn exit_code(&self) -> i32 {
        match self {
            Self::Hit { .. } => 0,
            Self::Miss { exit_code, .. } => *exit_code,
            Self::Passthrough { exit_code } => *exit_code,
        }
    }
}

/// Optional C/C++ compiler action cache backed by `ObjectPool` + `meta.sqlite` `action_cache`.
pub struct ActionCache;

impl ActionCache {
    /// Multicall entry point: execute a compiler command with transparent C/C++ `.o` caching.
    /// Returns the process exit code (0 on cache hit or successful compile).
    pub fn exec_compiler(pool: &ObjectPool, db: &ProjectDb, args: &[String]) -> i32 {
        match Self::exec_compiler_detailed(pool, db, args) {
            Ok(outcome) => outcome.exit_code(),
            Err(_) => {
                // On any unexpected internal cache error, never break the build: pass through.
                if args.is_empty() {
                    return 1;
                }
                run_passthrough(&args[0], &args[1..]).unwrap_or(1)
            }
        }
    }

    /// Detailed variant returning whether the command was a `Hit`, `Miss`, or `Passthrough`.
    pub fn exec_compiler_detailed(
        pool: &ObjectPool,
        db: &ProjectDb,
        args: &[String],
    ) -> Result<ActionExecOutcome> {
        if args.is_empty() {
            bail!("empty compiler invocation");
        }
        let compiler = &args[0];
        let compiler_args = &args[1..];

        let Some(parsed) = parse_cacheable_compile(compiler, compiler_args) else {
            let code = run_passthrough(compiler, compiler_args)?;
            let _ = bump_counter(db, CounterKind::Passthrough);
            return Ok(ActionExecOutcome::Passthrough { exit_code: code });
        };

        let key = compute_action_key(compiler, &parsed)?;

        // 1. Lookup in `action_cache` (short WAL read)
        let cached_oid: Option<ObjectId> = db.read(|conn| {
            let mut stmt = conn.prepare("SELECT object_id FROM action_cache WHERE key = ?1")?;
            let mut rows = stmt.query(params![&key])?;
            if let Some(r) = rows.next()? {
                let s: String = r.get(0)?;
                Ok(ObjectId::from_hex(&s).ok())
            } else {
                Ok(None)
            }
        })?;

        if let Some(oid) = cached_oid {
            if let Ok(raw) = pool.get_blob(&oid) {
                if let Ok((obj_bytes, dep_bytes)) = decode_artifact(&raw) {
                    // Only serve hit if depfile requirement is satisfied
                    let dep_ok = match (&parsed.dep_file, &dep_bytes) {
                        (Some(_), Some(_)) => true,
                        (None, _) => true,
                        (Some(_), None) => false,
                    };
                    if dep_ok {
                        write_output_file(&parsed.output_file, &obj_bytes)?;
                        if let (Some(dep_path), Some(dep_data)) = (&parsed.dep_file, &dep_bytes) {
                            write_output_file(dep_path, dep_data)?;
                        }
                        let now = now_unix();
                        let _ = db.write(|tx| {
                            tx.execute(
                                "UPDATE action_cache SET last_used_at = ?1 WHERE key = ?2",
                                params![now, &key],
                            )?;
                            Ok(())
                        });
                        let _ = bump_counter(db, CounterKind::Hit);
                        return Ok(ActionExecOutcome::Hit { key, object_id: oid });
                    }
                }
            }
        }

        // 2. Cache miss: invoke the real compiler outside any DB transaction!
        let exit_code = run_passthrough(compiler, compiler_args)?;
        let _ = bump_counter(db, CounterKind::Miss);

        if exit_code != 0 || !parsed.output_file.is_file() {
            return Ok(ActionExecOutcome::Miss {
                key,
                object_id: ObjectId::ZERO,
                exit_code,
            });
        }

        // 3. Store `.o` (and `.d` if present) in ObjectPool, then record in `action_cache` in a short WAL tx
        let obj_bytes = fs::read(&parsed.output_file)
            .with_context(|| format!("read compiled object {}", parsed.output_file.display()))?;
        let dep_bytes = match &parsed.dep_file {
            Some(dp) if dp.is_file() => Some(fs::read(dp)?),
            _ => None,
        };

        let payload = encode_artifact(&obj_bytes, dep_bytes.as_deref());
        let stored_len = payload.len() as u64;
        let oid = pool.put_blob(&payload)?;

        let now = now_unix();
        db.write(|tx| {
            tx.execute(
                "INSERT INTO action_cache(key, object_id, bytes, created_at, last_used_at)
                 VALUES(?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(key) DO UPDATE SET
                    object_id = excluded.object_id,
                    bytes = excluded.bytes,
                    last_used_at = excluded.last_used_at",
                params![&key, oid.to_hex(), stored_len as i64, now, now],
            )?;
            Ok(())
        })?;

        Ok(ActionExecOutcome::Miss { key, object_id: oid, exit_code: 0 })
    }

    /// Read compiler action cache hit/miss/passthrough counters and stored entry totals.
    pub fn stats(db: &ProjectDb) -> Result<ActionCacheStats> {
        let counters = read_counters(db);
        let (stored_entries, stored_bytes) = db.read(|conn| {
            let mut stmt = conn.prepare(
                "SELECT COUNT(*), COALESCE(SUM(bytes), 0) FROM action_cache WHERE key LIKE 'cc:%'",
            )?;
            let row = stmt.query_row([], |r| {
                let c: i64 = r.get(0)?;
                let b: i64 = r.get(1)?;
                Ok((c.max(0) as usize, b.max(0) as u64))
            })?;
            Ok(row)
        })?;
        Ok(ActionCacheStats {
            hits: counters.hits,
            misses: counters.misses,
            passthroughs: counters.passthroughs,
            stored_entries,
            stored_bytes,
        })
    }

    /// Reset hit/miss/passthrough counters to zero.
    pub fn zero_stats(db: &ProjectDb) -> Result<()> {
        write_counters(db, &PersistedCounters::default())
    }
}

// =============================================================================
// Command parsing & key calculation
// =============================================================================

#[derive(Debug)]
struct ParsedCompile {
    input_file: PathBuf,
    output_file: PathBuf,
    dep_file: Option<PathBuf>,
    canonical_args: Vec<String>,
    preprocess_args: Vec<String>,
    has_dash_include: bool,
}

fn is_supported_cc_binary(compiler: &str) -> bool {
    let base = Path::new(compiler)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let base = base.strip_suffix(".exe").unwrap_or(&base);
    matches!(base, "clang" | "clang++" | "cc" | "c++" | "gcc" | "g++")
        || base.starts_with("clang-")
        || base.starts_with("clang++-")
        || base.starts_with("gcc-")
        || base.starts_with("g++-")
}

fn is_c_cpp_source(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    matches!(
        ext,
        "c" | "cc" | "cpp" | "cxx" | "C" | "m" | "mm" | "i" | "ii" | "s" | "S"
    )
}

fn flag_takes_separate_arg(flag: &str) -> bool {
    matches!(
        flag,
        "-I" | "-isystem"
            | "-iquote"
            | "-idirafter"
            | "-include"
            | "-imacros"
            | "-D"
            | "-U"
            | "-x"
            | "-target"
            | "-arch"
            | "-isysroot"
            | "-iframework"
            | "-F"
            | "-L"
            | "-l"
            | "-B"
            | "--sysroot"
            | "-Xclang"
            | "-Xpreprocessor"
            | "-Xassembler"
            | "-Xlinker"
            | "-mllvm"
    )
}

fn parse_cacheable_compile(compiler: &str, args: &[String]) -> Option<ParsedCompile> {
    if !is_supported_cc_binary(compiler) {
        return None;
    }

    let mut has_c = false;
    let mut output_file: Option<PathBuf> = None;
    let mut dep_file: Option<PathBuf> = None;
    let mut has_md = false;
    let mut inputs: Vec<PathBuf> = Vec::new();
    let mut canonical_args: Vec<String> = Vec::new();
    let mut preprocess_args: Vec<String> = Vec::new();
    let mut has_dash_include = false;

    let mut i = 0usize;
    while i < args.len() {
        let a = &args[i];
        // Non-cacheable flags -> passthrough
        if matches!(
            a.as_str(),
            "-E" | "-S"
                | "-M"
                | "-MM"
                | "-save-temps"
                | "--save-temps"
                | "--version"
                | "-v"
                | "-###"
                | "-"
        ) || a.starts_with("@")
            || a.starts_with("-fprofile-")
            || a.starts_with("-ftest-coverage")
            || a.starts_with("--coverage")
        {
            return None;
        }

        if a == "-c" {
            has_c = true;
            i += 1;
            continue;
        }
        if a == "-o" {
            let next = args.get(i + 1)?;
            output_file = Some(PathBuf::from(next));
            i += 2;
            continue;
        }
        if let Some(rest) = a.strip_prefix("-o") {
            if !rest.is_empty() {
                output_file = Some(PathBuf::from(rest));
                i += 1;
                continue;
            }
        }
        if a == "-MF" {
            let next = args.get(i + 1)?;
            dep_file = Some(PathBuf::from(next));
            canonical_args.push("-MF".to_string());
            i += 2;
            continue;
        }
        if let Some(rest) = a.strip_prefix("-MF") {
            if !rest.is_empty() {
                dep_file = Some(PathBuf::from(rest));
                canonical_args.push("-MF".to_string());
                i += 1;
                continue;
            }
        }
        if a == "-MT" || a == "-MQ" {
            let next = args.get(i + 1)?;
            canonical_args.push(a.clone());
            canonical_args.push(next.clone());
            i += 2;
            continue;
        }
        if a == "-MD" || a == "-MMD" {
            has_md = true;
            canonical_args.push(a.clone());
            i += 1;
            continue;
        }
        if a == "-MP" {
            canonical_args.push(a.clone());
            i += 1;
            continue;
        }

        if flag_takes_separate_arg(a) {
            let next = args.get(i + 1)?;
            if a == "-include" || a == "-imacros" {
                has_dash_include = true;
            }
            canonical_args.push(a.clone());
            canonical_args.push(next.clone());
            preprocess_args.push(a.clone());
            preprocess_args.push(next.clone());
            i += 2;
            continue;
        }

        if a.starts_with('-') {
            if a.starts_with("-include") || a.starts_with("-imacros") {
                has_dash_include = true;
            }
            canonical_args.push(a.clone());
            preprocess_args.push(a.clone());
            i += 1;
            continue;
        }

        // Positional argument: candidate source file
        inputs.push(PathBuf::from(a));
        i += 1;
    }

    if !has_c || inputs.len() != 1 {
        return None;
    }
    let input_file = inputs.pop()?;
    if !is_c_cpp_source(&input_file) || !input_file.is_file() {
        return None;
    }
    let output_file = output_file?;
    if dep_file.is_none() && has_md {
        let mut d = output_file.clone();
        d.set_extension("d");
        dep_file = Some(d);
    }

    Some(ParsedCompile {
        input_file,
        output_file,
        dep_file,
        canonical_args,
        preprocess_args,
        has_dash_include,
    })
}

fn compute_action_key(compiler: &str, parsed: &ParsedCompile) -> Result<String> {
    let version = compiler_version_fingerprint(compiler);
    let raw_source = fs::read(&parsed.input_file)
        .with_context(|| format!("read input source {}", parsed.input_file.display()))?;

    let needs_preprocess = parsed.has_dash_include
        || source_contains_include(&raw_source);

    let effective_source: Vec<u8> = if needs_preprocess {
        match run_preprocessor(compiler, &parsed.preprocess_args, &parsed.input_file) {
            Some(pp) if !pp.is_empty() => pp,
            _ => raw_source,
        }
    } else {
        raw_source
    };

    let mut hasher = blake3::Hasher::new();
    hasher.update(b"layr-cc-v1\0");
    hasher.update(version.as_bytes());
    hasher.update(b"\0");
    for arg in &parsed.canonical_args {
        hasher.update(arg.as_bytes());
        hasher.update(b"\0");
    }
    if parsed.dep_file.is_some() {
        hasher.update(b"HAS_DEP=1\0");
    }
    hasher.update(&(effective_source.len() as u64).to_le_bytes());
    hasher.update(&effective_source);

    Ok(format!("cc:{}", hex::encode(hasher.finalize().as_bytes())))
}

fn source_contains_include(bytes: &[u8]) -> bool {
    let Ok(s) = std::str::from_utf8(bytes) else {
        return true;
    };
    s.lines().any(|line| {
        let t = line.trim_start();
        if let Some(rest) = t.strip_prefix('#') {
            let kw = rest.trim_start();
            kw.starts_with("include") || kw.starts_with("import")
        } else {
            false
        }
    })
}

fn run_preprocessor(compiler: &str, preprocess_args: &[String], input_file: &Path) -> Option<Vec<u8>> {
    let out = Command::new(compiler)
        .arg("-E")
        .args(preprocess_args)
        .arg(input_file)
        .output()
        .ok()?;
    if out.status.success() {
        Some(out.stdout)
    } else {
        None
    }
}

fn compiler_version_fingerprint(compiler: &str) -> String {
    let cache_key = compiler_identity_key(compiler);
    static VERSION_CACHE: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
    let map = VERSION_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(guard) = map.lock() {
        if let Some(v) = guard.get(&cache_key) {
            return v.clone();
        }
    }

    let version = match Command::new(compiler).arg("--version").output() {
        Ok(out) if out.status.success() => {
            let stdout = String::from_utf8_lossy(&out.stdout);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let combined = if !stdout.trim().is_empty() {
                stdout.trim().to_string()
            } else {
                stderr.trim().to_string()
            };
            format!("{cache_key}\n{combined}")
        }
        _ => cache_key.clone(),
    };

    if let Ok(mut guard) = map.lock() {
        guard.insert(cache_key, version.clone());
    }
    version
}

fn compiler_identity_key(compiler: &str) -> String {
    let p = Path::new(compiler);
    let resolved = if p.is_file() {
        fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
    } else {
        PathBuf::from(compiler)
    };
    if let Ok(meta) = fs::metadata(&resolved) {
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        format!("{}|{}|{}", resolved.display(), meta.len(), mtime)
    } else {
        compiler.to_string()
    }
}

fn run_passthrough(compiler: &str, args: &[String]) -> Result<i32> {
    let status = Command::new(compiler)
        .args(args)
        .status()
        .with_context(|| format!("exec compiler '{compiler}'"))?;
    Ok(status.code().unwrap_or(1))
}

fn write_output_file(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    fs::write(path, bytes).with_context(|| format!("write {}", path.display()))?;
    Ok(())
}

// =============================================================================
// Binary artifact codec & persisted hit/miss counters
// =============================================================================

fn encode_artifact(obj_bytes: &[u8], dep_bytes: Option<&[u8]>) -> Vec<u8> {
    let dep_len = dep_bytes.map_or(0usize, |d| d.len());
    let mut out = Vec::with_capacity(4 + 8 + 1 + 8 + obj_bytes.len() + dep_len);
    out.extend_from_slice(ARTIFACT_MAGIC);
    out.extend_from_slice(&(obj_bytes.len() as u64).to_le_bytes());
    out.push(if dep_bytes.is_some() { 1 } else { 0 });
    out.extend_from_slice(&(dep_len as u64).to_le_bytes());
    out.extend_from_slice(obj_bytes);
    if let Some(d) = dep_bytes {
        out.extend_from_slice(d);
    }
    out
}

fn decode_artifact(raw: &[u8]) -> Result<(Vec<u8>, Option<Vec<u8>>)> {
    if raw.len() < 21 || &raw[..4] != ARTIFACT_MAGIC {
        bail!("invalid action cache artifact frame");
    }
    let obj_len = u64::from_le_bytes(raw[4..12].try_into()?) as usize;
    let has_dep = raw[12] != 0;
    let dep_len = u64::from_le_bytes(raw[13..21].try_into()?) as usize;
    let expected = 21usize
        .checked_add(obj_len)
        .and_then(|v| v.checked_add(dep_len))
        .ok_or_else(|| anyhow!("overflow in action cache artifact lengths"))?;
    if raw.len() != expected {
        bail!("corrupted action cache artifact size");
    }
    let obj = raw[21..21 + obj_len].to_vec();
    let dep = if has_dep {
        Some(raw[21 + obj_len..].to_vec())
    } else {
        None
    };
    Ok((obj, dep))
}

#[derive(Clone, Copy)]
enum CounterKind {
    Hit,
    Miss,
    Passthrough,
}

static STATS_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

fn stats_file_path(db: &ProjectDb) -> PathBuf {
    db.path().with_file_name(STATS_FILE_NAME)
}

fn read_counters(db: &ProjectDb) -> PersistedCounters {
    let path = stats_file_path(db);
    fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn write_counters(db: &ProjectDb, c: &PersistedCounters) -> Result<()> {
    let lock = STATS_LOCK.get_or_init(|| Mutex::new(()));
    let _guard = lock.lock().map_err(|_| anyhow!("stats lock poisoned"))?;
    let path = stats_file_path(db);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    let bytes = serde_json::to_vec(c)?;
    fs::write(&tmp, bytes)?;
    fs::rename(&tmp, &path)?;
    Ok(())
}

fn bump_counter(db: &ProjectDb, kind: CounterKind) -> Result<()> {
    let lock = STATS_LOCK.get_or_init(|| Mutex::new(()));
    let _guard = lock.lock().map_err(|_| anyhow!("stats lock poisoned"))?;
    let path = stats_file_path(db);
    let mut c: PersistedCounters = fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    match kind {
        CounterKind::Hit => c.hits += 1,
        CounterKind::Miss => c.misses += 1,
        CounterKind::Passthrough => c.passthroughs += 1,
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    fs::write(&tmp, serde_json::to_vec(&c)?)?;
    fs::rename(&tmp, &path)?;
    Ok(())
}
