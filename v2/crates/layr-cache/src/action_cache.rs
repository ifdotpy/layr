//! Optional compact C/C++ compiler action cache (`layr-cc` multicall wrapper, ADR-0006).
//!
//! Strictly scoped to cacheable single-file C/C++ compilations (`clang`, `clang++`, `cc`,
//! `c++`, `gcc`, `g++` with `-c` and `-o <out>`). Everything else — including linking,
//! multi-file invocations, assembly, and all Rust (`rustc`/`cargo`) commands — passes through
//! transparently to the real tool.
//!
//! Soundness invariants (cf. `ifdotpy/layr#461`):
//! - Always invokes the compiler preprocessor (`-E`, preserving line markers) so newly
//!   preferred headers earlier in `-I` search order are always resolved by the compiler itself.
//! - Emits the caller's own depfile (`-MD`/`-MMD`/`-MF`/`-MT`/`-MQ`/`-MP`) during `-E` and
//!   caches only the compiled object `.o` (never rewrites or reuses stale depfiles).
//! - Keys on the live `--version` output (no persistent or stale compiler-version memo),
//!   invocation `cwd`, exact source spelling (for `__FILE__` and DWARF debug info),
//!   codegen-affecting env vars, canonical compiler flags, and preprocessed source bytes.
//! - Passes through transparently on any preprocessor failure, empty/failed `--version`,
//!   or non-deterministic `__DATE__`/`__TIME__`/`__TIMESTAMP__` macro usage.

use anyhow::{anyhow, bail, Context, Result};
use layr_core::{now_unix, ProjectDb};
use layr_objects::{ObjectId, ObjectPool};
use rusqlite::params;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::UNIX_EPOCH;

const ARTIFACT_MAGIC: &[u8; 4] = b"LCC2";
const STATS_FILE_NAME: &str = "action_cache_stats.json";
const COMPILER_DIGESTS_FILE_NAME: &str = "compiler_digests.json";
static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// Outcome of a remote peer action-cache lookup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RemoteActionGet {
    Hit(ObjectId, Vec<u8>),
    Miss,
    Error,
}

/// Optional remote backend for `layr-cc` action cache read-through / write-through over Layr peers.
///
/// Implementations must be fail-open: network errors or offline peers return `RemoteActionGet::Error`
/// / `false` (and emit a visible degraded-mode diagnostic) so compiler invocations never fail while
/// still surfacing peer degradation loudly.
pub trait ActionCacheRemote: Send + Sync {
    /// Look up `key` on configured peer remote(s), returning `Hit`, `Miss`, or `Error`.
    fn get_action(&self, key: &str) -> RemoteActionGet;

    /// Publish `(object_id, artifact_payload)` for `key` to writable peer remote(s).
    /// Returns `true` when all attempted peers succeeded, `false` if any peer failed or is in backoff.
    fn put_action(&self, key: &str, object_id: &ObjectId, payload: &[u8]) -> bool;
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
struct PersistedCounters {
    hits: u64,
    #[serde(default)]
    remote_hits: u64,
    #[serde(default)]
    remote_errors: u64,
    misses: u64,
    passthroughs: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ActionCacheStats {
    pub hits: u64,
    #[serde(default)]
    pub remote_hits: u64,
    #[serde(default)]
    pub remote_errors: u64,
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

struct TempFileGuard(Option<PathBuf>);

impl TempFileGuard {
    fn new(path: Option<PathBuf>) -> Self {
        Self(path)
    }

    fn take(&mut self) -> Option<PathBuf> {
        self.0.take()
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if let Some(p) = self.0.take() {
            let _ = fs::remove_file(p);
        }
    }
}

/// Optional C/C++ compiler action cache backed by `ObjectPool` + `meta.sqlite` `action_cache`.
pub struct ActionCache;

impl ActionCache {
    /// Multicall entry point: execute a compiler command with transparent C/C++ `.o` caching.
    /// Returns the process exit code (0 on cache hit or successful compile).
    pub fn exec_compiler(pool: &ObjectPool, db: &ProjectDb, args: &[String]) -> i32 {
        Self::exec_compiler_with_remote(pool, db, args, None)
    }

    /// Multicall entry point with optional peer read-through / write-through remote.
    pub fn exec_compiler_with_remote(
        pool: &ObjectPool,
        db: &ProjectDb,
        args: &[String],
        remote: Option<&dyn ActionCacheRemote>,
    ) -> i32 {
        match Self::exec_compiler_detailed_with_remote(pool, db, args, remote) {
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
        Self::exec_compiler_detailed_with_remote(pool, db, args, None)
    }

    /// Detailed variant with optional peer read-through / write-through remote.
    pub fn exec_compiler_detailed_with_remote(
        pool: &ObjectPool,
        db: &ProjectDb,
        args: &[String],
        remote: Option<&dyn ActionCacheRemote>,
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

        // Never cache sources using wall-clock macros; pass through directly.
        let raw_source = fs::read(&parsed.input_file)
            .with_context(|| format!("read input source {}", parsed.input_file.display()))?;
        if contains_time_macro(&raw_source) {
            let code = run_passthrough(compiler, compiler_args)?;
            let _ = bump_counter(db, CounterKind::Passthrough);
            return Ok(ActionExecOutcome::Passthrough { exit_code: code });
        }

        // Probe effective compiler version with current env; pass through on failure/empty.
        let Some(version) = compiler_version_fingerprint(db, compiler) else {
            let code = run_passthrough(compiler, compiler_args)?;
            let _ = bump_counter(db, CounterKind::Passthrough);
            return Ok(ActionExecOutcome::Passthrough { exit_code: code });
        };

        // Run the preprocessor to resolve all includes/search-order and emit the caller's depfile.
        let Some(pp) = run_preprocessor(compiler, &parsed) else {
            let code = run_passthrough(compiler, compiler_args)?;
            let _ = bump_counter(db, CounterKind::Passthrough);
            return Ok(ActionExecOutcome::Passthrough { exit_code: code });
        };
        let mut dep_tmp_guard = TempFileGuard::new(pp.dep_tmp_file);

        let key = compute_action_key(&version, &parsed, &pp.stdout)?;

        // 1. Lookup in local `action_cache` (short WAL read)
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
                if let Ok(obj_bytes) = decode_artifact(&raw) {
                    write_output_file_atomic(&parsed.output_file, &obj_bytes)?;
                    if let (Some(dep_dest), Some(dep_tmp)) =
                        (&parsed.dep_file, dep_tmp_guard.take())
                    {
                        commit_temp_file(&dep_tmp, dep_dest)?;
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

        // 1b. Local L1 miss -> check configured Layr peer remote(s) read-through (fail-open with loud diagnostic).
        if let Some(rem) = remote {
            match rem.get_action(&key) {
                RemoteActionGet::Hit(expected_oid, raw) => {
                    if let Ok(obj_bytes) = decode_artifact(&raw) {
                        if let Ok(stored_oid) = pool.put_blob(&raw) {
                            if stored_oid == expected_oid {
                                write_output_file_atomic(&parsed.output_file, &obj_bytes)?;
                                if let (Some(dep_dest), Some(dep_tmp)) =
                                    (&parsed.dep_file, dep_tmp_guard.take())
                                {
                                    commit_temp_file(&dep_tmp, dep_dest)?;
                                }
                                let now = now_unix();
                                let stored_len = raw.len() as i64;
                                let _ = db.write(|tx| {
                                    tx.execute(
                                        "INSERT INTO action_cache(key, object_id, bytes, created_at, last_used_at)
                                         VALUES(?1, ?2, ?3, ?4, ?5)
                                         ON CONFLICT(key) DO UPDATE SET
                                            object_id = excluded.object_id,
                                            bytes = excluded.bytes,
                                            last_used_at = excluded.last_used_at",
                                        params![&key, stored_oid.to_hex(), stored_len, now, now],
                                    )?;
                                    Ok(())
                                });
                                let _ = bump_counter(db, CounterKind::RemoteHit);
                                return Ok(ActionExecOutcome::Hit { key, object_id: stored_oid });
                            }
                        }
                    }
                    let _ = bump_counter(db, CounterKind::RemoteError);
                }
                RemoteActionGet::Error => {
                    let _ = bump_counter(db, CounterKind::RemoteError);
                }
                RemoteActionGet::Miss => {}
            }
        }

        // Drop temp depfile before invoking the real compiler so the compiler writes dep_file itself.
        drop(dep_tmp_guard);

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

        // 3. Store compiled `.o` only (never `.d`) in ObjectPool, then record in `action_cache`.
        let obj_bytes = fs::read(&parsed.output_file)
            .with_context(|| format!("read compiled object {}", parsed.output_file.display()))?;
        let payload = encode_artifact(&obj_bytes);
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

        // 4. Write-through to configured writable Layr peer(s) (fail-open with loud diagnostic).
        if let Some(rem) = remote {
            if !rem.put_action(&key, &oid, &payload) {
                let _ = bump_counter(db, CounterKind::RemoteError);
            }
        }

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
            remote_hits: counters.remote_hits,
            remote_errors: counters.remote_errors,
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
    input_spelling: String,
    output_file: PathBuf,
    output_spelling: String,
    dep_file: Option<PathBuf>,
    dep_flags: Vec<String>,
    dep_target_flags: Vec<String>,
    canonical_args: Vec<String>,
    preprocess_args: Vec<String>,
}

struct PreprocessResult {
    stdout: Vec<u8>,
    dep_tmp_file: Option<PathBuf>,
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
        "c" | "cc" | "cpp" | "cxx" | "C" | "m" | "mm" | "i" | "ii"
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
    let mut output_spelling: Option<String> = None;
    let mut dep_file: Option<PathBuf> = None;
    let mut has_md = false;
    let mut dep_flags: Vec<String> = Vec::new();
    let mut dep_target_flags: Vec<String> = Vec::new();
    let mut inputs: Vec<(PathBuf, String)> = Vec::new();
    let mut canonical_args: Vec<String> = Vec::new();
    let mut preprocess_args: Vec<String> = Vec::new();

    let mut i = 0usize;
    while i < args.len() {
        let a = &args[i];
        // Non-cacheable flags -> passthrough
        if matches!(
            a.as_str(),
            "-E" | "-S"
                | "-M"
                | "-MM"
                | "-MV"
                | "-MJ"
                | "-save-temps"
                | "--save-temps"
                | "--version"
                | "-v"
                | "-###"
                | "-"
        ) || a.starts_with("@")
            || a.starts_with("-Wp,-M")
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
            output_spelling = Some(next.clone());
            i += 2;
            continue;
        }
        if let Some(rest) = a.strip_prefix("-o") {
            if !rest.is_empty() {
                output_file = Some(PathBuf::from(rest));
                output_spelling = Some(rest.to_string());
                i += 1;
                continue;
            }
        }
        if a == "-MF" {
            let next = args.get(i + 1)?;
            dep_file = Some(PathBuf::from(next));
            i += 2;
            continue;
        }
        if let Some(rest) = a.strip_prefix("-MF") {
            if !rest.is_empty() {
                dep_file = Some(PathBuf::from(rest));
                i += 1;
                continue;
            }
        }
        if a == "-MT" || a == "-MQ" {
            let next = args.get(i + 1)?;
            dep_target_flags.push(a.clone());
            dep_target_flags.push(next.clone());
            i += 2;
            continue;
        }
        if let Some(rest) = a.strip_prefix("-MT") {
            if !rest.is_empty() {
                dep_target_flags.push("-MT".to_string());
                dep_target_flags.push(rest.to_string());
                i += 1;
                continue;
            }
        }
        if let Some(rest) = a.strip_prefix("-MQ") {
            if !rest.is_empty() {
                dep_target_flags.push("-MQ".to_string());
                dep_target_flags.push(rest.to_string());
                i += 1;
                continue;
            }
        }
        if a == "-MD" || a == "-MMD" {
            has_md = true;
            dep_flags.push(a.clone());
            i += 1;
            continue;
        }
        if a == "-MP" || a == "-MG" {
            dep_flags.push(a.clone());
            i += 1;
            continue;
        }

        if flag_takes_separate_arg(a) {
            let next = args.get(i + 1)?;
            canonical_args.push(a.clone());
            canonical_args.push(next.clone());
            preprocess_args.push(a.clone());
            preprocess_args.push(next.clone());
            i += 2;
            continue;
        }

        if a.starts_with('-') {
            canonical_args.push(a.clone());
            preprocess_args.push(a.clone());
            i += 1;
            continue;
        }

        // Positional argument: candidate source file
        inputs.push((PathBuf::from(a), a.clone()));
        i += 1;
    }

    if !has_c || inputs.len() != 1 {
        return None;
    }
    let (input_file, input_spelling) = inputs.pop()?;
    if !is_c_cpp_source(&input_file) || !input_file.is_file() {
        return None;
    }
    let output_file = output_file?;
    let output_spelling = output_spelling?;
    if dep_file.is_none() && has_md {
        let mut d = output_file.clone();
        d.set_extension("d");
        dep_file = Some(d);
    }

    Some(ParsedCompile {
        input_file,
        input_spelling,
        output_file,
        output_spelling,
        dep_file,
        dep_flags,
        dep_target_flags,
        canonical_args,
        preprocess_args,
    })
}

fn contains_time_macro(bytes: &[u8]) -> bool {
    let Ok(s) = std::str::from_utf8(bytes) else {
        return false;
    };
    s.contains("__DATE__") || s.contains("__TIME__") || s.contains("__TIMESTAMP__")
}

fn run_preprocessor(compiler: &str, parsed: &ParsedCompile) -> Option<PreprocessResult> {
    let mut cmd = Command::new(compiler);
    cmd.arg("-E");
    cmd.args(&parsed.preprocess_args);

    let dep_tmp_file = if let Some(dep_dest) = &parsed.dep_file {
        let parent = dep_dest
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent).ok()?;
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = parent.join(format!(
            ".layr-cc-dep.{}.{}.tmp",
            std::process::id(),
            seq
        ));
        cmd.args(&parsed.dep_flags);
        cmd.arg("-MF").arg(&tmp);
        if parsed.dep_target_flags.is_empty() {
            cmd.arg("-MQ").arg(&parsed.output_spelling);
        } else {
            cmd.args(&parsed.dep_target_flags);
        }
        Some(tmp)
    } else {
        None
    };

    cmd.arg(&parsed.input_file);

    let out = match cmd.output() {
        Ok(o) => o,
        Err(_) => {
            if let Some(tmp) = dep_tmp_file {
                let _ = fs::remove_file(tmp);
            }
            return None;
        }
    };

    if !out.status.success() {
        if let Some(tmp) = dep_tmp_file {
            let _ = fs::remove_file(tmp);
        }
        return None;
    }

    if let Some(ref tmp) = dep_tmp_file {
        if !tmp.is_file() {
            let _ = fs::remove_file(tmp);
            return None;
        }
    }

    Some(PreprocessResult {
        stdout: out.stdout,
        dep_tmp_file,
    })
}

fn has_explicit_compilation_dir(args: &[String]) -> bool {
    args.iter().any(|a| {
        a.starts_with("-fdebug-compilation-dir=")
            || a.starts_with("-ffile-compilation-dir=")
            || a == "-fdebug-compilation-dir"
            || a == "-ffile-compilation-dir"
    })
}

fn compute_action_key(
    version: &str,
    parsed: &ParsedCompile,
    preprocessed_source: &[u8],
) -> Result<String> {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"layr-cc-v2\0");
    hasher.update(version.as_bytes());
    if !has_explicit_compilation_dir(&parsed.canonical_args) {
        let cwd = std::env::current_dir().context("resolve cwd for action cache key")?;
        hasher.update(b"\0cwd=");
        hasher.update(cwd.to_string_lossy().as_bytes());
    }
    hasher.update(b"\0src=");
    hasher.update(parsed.input_spelling.as_bytes());
    hasher.update(b"\0");

    // Hash codegen-affecting environment variables in deterministic order.
    for var in [
        "SDKROOT",
        "DEVELOPER_DIR",
        "MACOSX_DEPLOYMENT_TARGET",
        "IPHONEOS_DEPLOYMENT_TARGET",
        "ZERO_AR_DATE",
        "SOURCE_DATE_EPOCH",
        "GCC_EXEC_PREFIX",
        "COMPILER_PATH",
    ] {
        if let Ok(val) = std::env::var(var) {
            hasher.update(b"env:");
            hasher.update(var.as_bytes());
            hasher.update(b"=");
            hasher.update(val.as_bytes());
            hasher.update(b"\0");
        }
    }

    for arg in &parsed.canonical_args {
        hasher.update(arg.as_bytes());
        hasher.update(b"\0");
    }
    hasher.update(&(preprocessed_source.len() as u64).to_le_bytes());
    hasher.update(preprocessed_source);

    Ok(format!("cc:{}", hex::encode(hasher.finalize().as_bytes())))
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct CachedCompilerDigest {
    len: u64,
    mtime_secs: u64,
    mtime_nanos: u32,
    blake3: String,
}

fn resolve_compiler_on_path(compiler: &str) -> Option<PathBuf> {
    let p = Path::new(compiler);
    if p.components().count() > 1 || p.is_absolute() {
        return p.is_file().then(|| fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf()));
    }
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let cand = dir.join(compiler);
        if cand.is_file() {
            return Some(fs::canonicalize(&cand).unwrap_or(cand));
        }
    }
    None
}

fn hash_file_blake3(path: &Path) -> Result<String> {
    use std::io::Read;
    let mut f = fs::File::open(path)?;
    let mut hasher = blake3::Hasher::new();
    let mut buf = [0u8; 256 * 1024];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize().as_bytes()))
}

fn compiler_version_fingerprint(db: &ProjectDb, compiler: &str) -> Option<String> {
    let out = Command::new(compiler).arg("--version").output().ok()?;
    if !out.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    let combined = if !stdout.trim().is_empty() {
        stdout.trim().to_string()
    } else if !stderr.trim().is_empty() {
        stderr.trim().to_string()
    } else {
        return None;
    };
    let identity = compiler_identity_key(db, compiler);
    Some(format!("{identity}\n{combined}"))
}

/// Content-addressed compiler binary identity (`blake3:<hex>`), memoized locally by
/// `(canon_path, len, mtime_secs, mtime_nanos)` so identical pinned compilers produce identical
/// action keys across machines regardless of install path or extraction timestamp, while any
/// in-place binary replacement invalidates immediately.
fn compiler_identity_key(db: &ProjectDb, compiler: &str) -> String {
    let Some(resolved) = resolve_compiler_on_path(compiler) else {
        return compiler.to_string();
    };
    let Ok(meta) = fs::metadata(&resolved) else {
        return compiler.to_string();
    };
    let len = meta.len();
    let (mtime_secs, mtime_nanos) = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| (d.as_secs(), d.subsec_nanos()))
        .unwrap_or((0, 0));

    let cache_path = db.path().with_file_name(COMPILER_DIGESTS_FILE_NAME);
    let path_key = resolved.to_string_lossy().to_string();
    let mut map: std::collections::BTreeMap<String, CachedCompilerDigest> =
        fs::read_to_string(&cache_path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();

    if let Some(entry) = map.get(&path_key) {
        if entry.len == len
            && entry.mtime_secs == mtime_secs
            && entry.mtime_nanos == mtime_nanos
        {
            return format!("blake3:{}", entry.blake3);
        }
    }

    match hash_file_blake3(&resolved) {
        Ok(digest) => {
            map.insert(
                path_key,
                CachedCompilerDigest {
                    len,
                    mtime_secs,
                    mtime_nanos,
                    blake3: digest.clone(),
                },
            );
            if let Ok(bytes) = serde_json::to_vec(&map) {
                let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
                let tmp = cache_path.with_extension(format!("tmp.{}.{seq}", std::process::id()));
                if fs::write(&tmp, bytes).is_ok() {
                    let _ = fs::rename(&tmp, &cache_path);
                }
            }
            format!("blake3:{digest}")
        }
        Err(_) => format!("{}|{}|{}", resolved.display(), len, mtime_secs),
    }
}

fn run_passthrough(compiler: &str, args: &[String]) -> Result<i32> {
    let status = Command::new(compiler)
        .args(args)
        .status()
        .with_context(|| format!("exec compiler '{compiler}'"))?;
    Ok(status.code().unwrap_or(1))
}

fn write_output_file_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let file_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("out");
    let tmp = parent.join(format!(
        ".{file_name}.layr-cc.{}.{}.tmp",
        std::process::id(),
        seq
    ));
    fs::write(&tmp, bytes).with_context(|| format!("write temp {}", tmp.display()))?;
    if let Err(e) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("rename {} -> {}", tmp.display(), path.display()));
    }
    Ok(())
}

fn commit_temp_file(tmp: &Path, dest: &Path) -> Result<()> {
    if let Some(parent) = dest.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    if let Err(e) = fs::rename(tmp, dest) {
        let _ = fs::remove_file(tmp);
        return Err(e).with_context(|| format!("rename {} -> {}", tmp.display(), dest.display()));
    }
    Ok(())
}

// =============================================================================
// Binary artifact codec & persisted hit/miss counters
// =============================================================================

fn encode_artifact(obj_bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + 8 + obj_bytes.len());
    out.extend_from_slice(ARTIFACT_MAGIC);
    out.extend_from_slice(&(obj_bytes.len() as u64).to_le_bytes());
    out.extend_from_slice(obj_bytes);
    out
}

fn decode_artifact(raw: &[u8]) -> Result<Vec<u8>> {
    if raw.len() < 12 || &raw[..4] != ARTIFACT_MAGIC {
        bail!("invalid action cache artifact frame");
    }
    let obj_len = u64::from_le_bytes(raw[4..12].try_into()?) as usize;
    let expected = 12usize
        .checked_add(obj_len)
        .ok_or_else(|| anyhow!("overflow in action cache artifact length"))?;
    if raw.len() != expected {
        bail!("corrupted action cache artifact size");
    }
    Ok(raw[12..].to_vec())
}

#[derive(Clone, Copy)]
enum CounterKind {
    Hit,
    RemoteHit,
    RemoteError,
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
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_extension(format!("tmp.{}.{seq}", std::process::id()));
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
        CounterKind::RemoteHit => {
            c.hits += 1;
            c.remote_hits += 1;
        }
        CounterKind::RemoteError => c.remote_errors += 1,
        CounterKind::Miss => c.misses += 1,
        CounterKind::Passthrough => c.passthroughs += 1,
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_extension(format!("tmp.{}.{seq}", std::process::id()));
    fs::write(&tmp, serde_json::to_vec(&c)?)?;
    fs::rename(&tmp, &path)?;
    Ok(())
}
