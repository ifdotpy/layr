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
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::UNIX_EPOCH;

const ARTIFACT_MAGIC: &[u8; 4] = b"LCC2";
const STATS_FILE_NAME: &str = "action_cache_stats.json";
const COMPILER_DIGESTS_FILE_NAME: &str = "compiler_digests.json";
const PROFILE_DIGESTS_FILE_NAME: &str = "profile_digests.json";
static TMP_SEQ: AtomicU64 = AtomicU64::new(1);
static PROFILE_DIGESTS_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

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
    direct_hits: u64,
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
    pub direct_hits: u64,
    #[serde(default)]
    pub remote_hits: u64,
    #[serde(default)]
    pub remote_errors: u64,
    pub misses: u64,
    pub passthroughs: u64,
    pub stored_entries: usize,
    pub stored_bytes: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct DirectManifest {
    action_key: String,
    /// `(resolved_header_path, content_blake3_hex)` for every included header.
    headers: Vec<(String, String)>,
    /// Candidate paths in earlier include search dirs that MUST NOT exist (prevents `#461` Case 3a).
    shadow_probes: Vec<String>,
    /// Dependency paths as emitted by the compiler preprocessor (used to emit fresh `.d` on direct hit).
    dep_paths: Vec<String>,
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

/// Explicit execution context so `ActionCache` can run safely both in-process and inside
/// a long-lived `layr` daemon serving multiple concurrent `layr-cc` clients from different cwds.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ActionExecCtx {
    pub cwd: PathBuf,
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub disable_direct: bool,
}

pub const CODEGEN_ENV_VARS: &[&str] = &[
    "SDKROOT",
    "DEVELOPER_DIR",
    "MACOSX_DEPLOYMENT_TARGET",
    "IPHONEOS_DEPLOYMENT_TARGET",
    "ZERO_AR_DATE",
    "SOURCE_DATE_EPOCH",
    "GCC_EXEC_PREFIX",
    "COMPILER_PATH",
];

impl ActionExecCtx {
    pub fn from_current_process() -> Self {
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let mut env = BTreeMap::new();
        for &var in CODEGEN_ENV_VARS {
            if let Ok(val) = std::env::var(var) {
                env.insert(var.to_string(), val);
            }
        }
        let disable_direct = std::env::var("LAYR_CC_DISABLE_DIRECT")
            .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
            .unwrap_or(false);
        Self {
            cwd,
            env,
            disable_direct,
        }
    }
}

/// Metadata captured on a cache miss so the client can invoke the real compiler locally
/// (preserving process group, stdio, and signals) and then hand the compiled `.o` back to store.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PreparedCompileMiss {
    pub action_key: String,
    pub direct_key: String,
    pub cwd: PathBuf,
    pub input_file: PathBuf,
    pub output_file: PathBuf,
    pub canonical_args: Vec<String>,
    pub dep_paths: Option<Vec<String>>,
}

#[derive(Clone, Debug)]
pub enum ActionLookupOutcome {
    Hit { key: String, object_id: ObjectId },
    Miss(PreparedCompileMiss),
    Passthrough,
}

fn resolve_under(cwd: &Path, p: &Path) -> PathBuf {
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        cwd.join(p)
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

    /// Phase 1 (daemon-safe): perform Direct Mode + `-E` + local L1 + remote peer lookup without
    /// ever executing the real compiler (`-c`) or mutating process-global cwd/env.
    pub fn lookup_in_ctx(
        pool: &ObjectPool,
        db: &ProjectDb,
        args: &[String],
        ctx: &ActionExecCtx,
        remote: Option<&dyn ActionCacheRemote>,
    ) -> Result<ActionLookupOutcome> {
        if args.is_empty() {
            bail!("empty compiler invocation");
        }
        let compiler = &args[0];
        let compiler_args = &args[1..];

        let Some(parsed) = parse_cacheable_compile(db, compiler, compiler_args, &ctx.cwd) else {
            let _ = bump_counter(db, CounterKind::Passthrough);
            return Ok(ActionLookupOutcome::Passthrough);
        };

        let abs_input = resolve_under(&ctx.cwd, &parsed.input_file);
        let raw_source = fs::read(&abs_input)
            .with_context(|| format!("read input source {}", abs_input.display()))?;
        if contains_time_macro(&raw_source) {
            let _ = bump_counter(db, CounterKind::Passthrough);
            return Ok(ActionLookupOutcome::Passthrough);
        }

        let Some(version) = compiler_version_fingerprint(db, compiler, &ctx.cwd, &ctx.env) else {
            let _ = bump_counter(db, CounterKind::Passthrough);
            return Ok(ActionLookupOutcome::Passthrough);
        };

        let direct_key = compute_direct_key(&version, &parsed, &raw_source, ctx);

        // 0. Direct Mode fast path (zero `clang -E` spawn!).
        if !ctx.disable_direct {
            if let Some(ActionExecOutcome::Hit { key, object_id }) =
                try_direct_mode_hit(pool, db, &parsed, &direct_key, ctx, remote)?
            {
                return Ok(ActionLookupOutcome::Hit { key, object_id });
            }
        }

        // Run preprocessor to resolve includes and emit caller's depfile.
        let Some(pp) = run_preprocessor(compiler, &parsed, ctx) else {
            let _ = bump_counter(db, CounterKind::Passthrough);
            return Ok(ActionLookupOutcome::Passthrough);
        };
        let mut dep_tmp_guard = TempFileGuard::new(pp.dep_tmp_file);
        let parsed_deps = dep_tmp_guard
            .0
            .as_deref()
            .and_then(|p| fs::read_to_string(p).ok())
            .map(|txt| parse_makefile_deps(&txt));

        let key = compute_action_key(&version, &parsed, &pp.stdout, ctx);
        let abs_output = resolve_under(&ctx.cwd, &parsed.output_file);

        // 1. Lookup in local `action_cache`
        if let Some(oid) = lookup_action_oid(db, &key)? {
            if let Ok(raw) = pool.get_blob(&oid) {
                if let Ok(obj_bytes) = decode_artifact(&raw) {
                    write_output_file_atomic(&abs_output, &obj_bytes)?;
                    if let (Some(dep_dest), Some(dep_tmp)) =
                        (&parsed.dep_file, dep_tmp_guard.take())
                    {
                        commit_temp_file(&dep_tmp, &resolve_under(&ctx.cwd, dep_dest))?;
                    }
                    let now = now_unix();
                    let _ = db.write(|tx| {
                        tx.execute(
                            "UPDATE action_cache SET last_used_at = ?1 WHERE key = ?2",
                            params![now, &key],
                        )?;
                        Ok(())
                    });
                    if let Some(ref deps) = parsed_deps {
                        let _ = store_direct_manifest(
                            pool,
                            db,
                            &parsed.input_file,
                            &parsed.canonical_args,
                            &ctx.cwd,
                            &direct_key,
                            &key,
                            deps,
                        );
                    }
                    let _ = bump_counter(db, CounterKind::Hit);
                    return Ok(ActionLookupOutcome::Hit { key, object_id: oid });
                }
            }
        }

        // 1b. Local L1 miss -> check configured Layr peer remote(s) read-through.
        if let Some(rem) = remote {
            match rem.get_action(&key) {
                RemoteActionGet::Hit(expected_oid, raw) => {
                    if let Ok(obj_bytes) = decode_artifact(&raw) {
                        if let Ok(stored_oid) = pool.put_blob(&raw) {
                            if stored_oid == expected_oid {
                                write_output_file_atomic(&abs_output, &obj_bytes)?;
                                if let (Some(dep_dest), Some(dep_tmp)) =
                                    (&parsed.dep_file, dep_tmp_guard.take())
                                {
                                    commit_temp_file(&dep_tmp, &resolve_under(&ctx.cwd, dep_dest))?;
                                }
                                upsert_action_row(db, &key, &stored_oid, raw.len() as i64)?;
                                if let Some(ref deps) = parsed_deps {
                                    let _ = store_direct_manifest(
                                        pool,
                                        db,
                                        &parsed.input_file,
                                        &parsed.canonical_args,
                                        &ctx.cwd,
                                        &direct_key,
                                        &key,
                                        deps,
                                    );
                                }
                                let _ = bump_counter(db, CounterKind::RemoteHit);
                                return Ok(ActionLookupOutcome::Hit {
                                    key,
                                    object_id: stored_oid,
                                });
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

        // Drop temp depfile before the caller invokes the real compiler.
        drop(dep_tmp_guard);
        Ok(ActionLookupOutcome::Miss(PreparedCompileMiss {
            action_key: key,
            direct_key,
            cwd: ctx.cwd.clone(),
            input_file: parsed.input_file,
            output_file: parsed.output_file,
            canonical_args: parsed.canonical_args,
            dep_paths: parsed_deps,
        }))
    }

    /// Phase 2 (daemon-safe): store the compiled `.o` locally + record Direct Mode manifest.
    /// Returns `Some((key, oid, payload))` for the caller/daemon to push to remote peers.
    pub fn store_prepared(
        pool: &ObjectPool,
        db: &ProjectDb,
        prepared: &PreparedCompileMiss,
    ) -> Result<Option<(String, ObjectId, Vec<u8>)>> {
        let _ = bump_counter(db, CounterKind::Miss);
        let abs_output = resolve_under(&prepared.cwd, &prepared.output_file);
        if !abs_output.is_file() {
            return Ok(None);
        }
        let obj_bytes = fs::read(&abs_output)
            .with_context(|| format!("read compiled object {}", abs_output.display()))?;
        let payload = encode_artifact(&obj_bytes);
        let stored_len = payload.len() as u64;
        let oid = pool.put_blob(&payload)?;
        upsert_action_row(db, &prepared.action_key, &oid, stored_len as i64)?;
        if let Some(ref deps) = prepared.dep_paths {
            let _ = store_direct_manifest(
                pool,
                db,
                &prepared.input_file,
                &prepared.canonical_args,
                &prepared.cwd,
                &prepared.direct_key,
                &prepared.action_key,
                deps,
            );
        }
        Ok(Some((prepared.action_key.clone(), oid, payload)))
    }

    /// Record a remote write-through error in persisted counters (used by async daemon uploader).
    pub fn record_remote_error(db: &ProjectDb) {
        let _ = bump_counter(db, CounterKind::RemoteError);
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
        let ctx = ActionExecCtx::from_current_process();

        match Self::lookup_in_ctx(pool, db, args, &ctx, remote)? {
            ActionLookupOutcome::Hit { key, object_id } => {
                Ok(ActionExecOutcome::Hit { key, object_id })
            }
            ActionLookupOutcome::Passthrough => {
                let code = run_passthrough(compiler, compiler_args)?;
                Ok(ActionExecOutcome::Passthrough { exit_code: code })
            }
            ActionLookupOutcome::Miss(prepared) => {
                let exit_code = run_passthrough(compiler, compiler_args)?;
                if exit_code != 0 {
                    let _ = bump_counter(db, CounterKind::Miss);
                    return Ok(ActionExecOutcome::Miss {
                        key: prepared.action_key,
                        object_id: ObjectId::ZERO,
                        exit_code,
                    });
                }
                match Self::store_prepared(pool, db, &prepared)? {
                    Some((key, oid, payload)) => {
                        if let Some(rem) = remote {
                            if !rem.put_action(&key, &oid, &payload) {
                                Self::record_remote_error(db);
                            }
                        }
                        Ok(ActionExecOutcome::Miss {
                            key,
                            object_id: oid,
                            exit_code: 0,
                        })
                    }
                    None => Ok(ActionExecOutcome::Miss {
                        key: prepared.action_key,
                        object_id: ObjectId::ZERO,
                        exit_code: 0,
                    }),
                }
            }
        }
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
            direct_hits: counters.direct_hits,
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

fn profile_use_flag_prefix(flag: &str) -> Option<(&'static str, &str)> {
    for prefix in [
        "-fprofile-use=",
        "-fprofile-instr-use=",
        "-fprofile-sample-use=",
    ] {
        if let Some(rest) = flag.strip_prefix(prefix) {
            if !rest.is_empty() {
                return Some((prefix, rest));
            }
        }
    }
    None
}

fn records_command_line(args: &[String]) -> bool {
    let mut g_record = false;
    let mut f_record = false;
    for a in args {
        match a.as_str() {
            "-grecord-command-line" | "-grecord-gcc-switches" => g_record = true,
            "-gno-record-command-line" | "-gno-record-gcc-switches" => g_record = false,
            "-frecord-command-line" | "-frecord-gcc-switches" => f_record = true,
            "-fno-record-command-line" | "-fno-record-gcc-switches" => f_record = false,
            _ => {}
        }
    }
    g_record || f_record
}

fn parse_cacheable_compile(
    db: &ProjectDb,
    compiler: &str,
    args: &[String],
    cwd: &Path,
) -> Option<ParsedCompile> {
    if !is_supported_cc_binary(compiler) {
        return None;
    }

    let preserve_profile_spelling = records_command_line(args);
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
        // Read-only PGO profile inputs (`-fprofile-use=<file>`, `-fprofile-instr-use=<file>`,
        // `-fprofile-sample-use=<file>`): hash the profile file contents into `canonical_args`
        // (normalized by BLAKE3 digest unless `-grecord-command-line` / `-grecord-gcc-switches`
        // embeds the raw flag spelling in debug info) and omit from `-E` preprocessing. Missing
        // files, directories (e.g. GCC `.gcda` dirs), and all generating/other `-fprofile-*`
        // flags remain passthrough.
        if let Some((prefix, raw_path)) = profile_use_flag_prefix(a) {
            let abs = resolve_under(cwd, Path::new(raw_path));
            let digest = profile_input_digest(db, &abs)?;
            if preserve_profile_spelling {
                canonical_args.push(format!("{prefix}{raw_path}#blake3:{digest}"));
            } else {
                canonical_args.push(format!("{prefix}blake3:{digest}"));
            }
            i += 1;
            continue;
        }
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
    if !is_c_cpp_source(&input_file) || !resolve_under(cwd, &input_file).is_file() {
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

fn run_preprocessor(
    compiler: &str,
    parsed: &ParsedCompile,
    ctx: &ActionExecCtx,
) -> Option<PreprocessResult> {
    let mut cmd = Command::new(compiler);
    cmd.current_dir(&ctx.cwd);
    for &var in CODEGEN_ENV_VARS {
        if let Some(val) = ctx.env.get(var) {
            cmd.env(var, val);
        } else {
            cmd.env_remove(var);
        }
    }
    cmd.arg("-E");
    cmd.args(&parsed.preprocess_args);

    let dep_tmp_file = if let Some(dep_dest) = &parsed.dep_file {
        let abs_dep = resolve_under(&ctx.cwd, dep_dest);
        let parent = abs_dep
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(&ctx.cwd);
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
        // Even when the caller did not ask for a depfile, emit an ephemeral depfile during `-E`
        // so Direct Mode learns the exact included headers.
        let abs_out = resolve_under(&ctx.cwd, &parsed.output_file);
        let parent = abs_out
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(&ctx.cwd);
        if fs::create_dir_all(parent).is_ok() {
            let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let tmp = parent.join(format!(
                ".layr-cc-dm-dep.{}.{}.tmp",
                std::process::id(),
                seq
            ));
            cmd.arg("-MMD").arg("-MF").arg(&tmp).arg("-MQ").arg(&parsed.output_spelling);
            Some(tmp)
        } else {
            None
        }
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
    ctx: &ActionExecCtx,
) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"layr-cc-v2\0");
    hasher.update(version.as_bytes());
    if !has_explicit_compilation_dir(&parsed.canonical_args) {
        hasher.update(b"\0cwd=");
        hasher.update(ctx.cwd.to_string_lossy().as_bytes());
    }
    hasher.update(b"\0src=");
    hasher.update(parsed.input_spelling.as_bytes());
    hasher.update(b"\0");

    // Hash codegen-affecting environment variables in deterministic order.
    for &var in CODEGEN_ENV_VARS {
        if let Some(val) = ctx.env.get(var) {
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

    format!("cc:{}", hex::encode(hasher.finalize().as_bytes()))
}

fn lookup_action_oid(db: &ProjectDb, key: &str) -> Result<Option<ObjectId>> {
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

fn upsert_action_row(db: &ProjectDb, key: &str, oid: &ObjectId, stored_len: i64) -> Result<()> {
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

fn compute_direct_key(
    version: &str,
    parsed: &ParsedCompile,
    raw_source: &[u8],
    ctx: &ActionExecCtx,
) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"layr-cc-direct-v1\0");
    hasher.update(version.as_bytes());
    if !has_explicit_compilation_dir(&parsed.canonical_args) {
        hasher.update(b"\0cwd=");
        hasher.update(ctx.cwd.to_string_lossy().as_bytes());
    }
    hasher.update(b"\0src=");
    hasher.update(parsed.input_spelling.as_bytes());
    hasher.update(b"\0");
    for &var in CODEGEN_ENV_VARS {
        if let Some(val) = ctx.env.get(var) {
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
    hasher.update(blake3::hash(raw_source).as_bytes());
    format!("dm:{}", hex::encode(hasher.finalize().as_bytes()))
}

fn extract_include_search_dirs(input_file: &Path, canonical_args: &[String], cwd: &Path) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(parent) = input_file.parent() {
        let p = if parent.as_os_str().is_empty() {
            cwd.to_path_buf()
        } else {
            resolve_under(cwd, parent)
        };
        dirs.push(fs::canonicalize(&p).unwrap_or(p));
    }
    let args = canonical_args;
    let mut i = 0usize;
    while i < args.len() {
        let a = &args[i];
        let dir_str: Option<&str> = match a.as_str() {
            "-I" | "-isystem" | "-iquote" | "-idirafter" => {
                let next = args.get(i + 1).map(|s| s.as_str());
                i += 2;
                next
            }
            _ if a.starts_with("-I") && a.len() > 2 => {
                i += 1;
                Some(&a[2..])
            }
            _ if a.starts_with("-isystem") && a.len() > 8 => {
                i += 1;
                Some(&a[8..])
            }
            _ if a.starts_with("-iquote") && a.len() > 7 => {
                i += 1;
                Some(&a[7..])
            }
            _ if a.starts_with("-idirafter") && a.len() > 10 => {
                i += 1;
                Some(&a[10..])
            }
            _ => {
                i += 1;
                None
            }
        };
        if let Some(d) = dir_str {
            if !d.is_empty() && d != "-" {
                let p = PathBuf::from(d);
                let full = if p.is_absolute() { p } else { cwd.join(p) };
                let canon = fs::canonicalize(&full).unwrap_or(full);
                if !dirs.contains(&canon) {
                    dirs.push(canon);
                }
            }
        }
    }
    dirs
}

/// Parse a Makefile `.d` depfile into the ordered list of dependency paths (skipping the target).
fn parse_makefile_deps(text: &str) -> Vec<String> {
    // Join Makefile line continuations (`\` + optional CR + LF).
    let joined = text.replace("\\\r\n", " ").replace("\\\n", " ");
    let Some(first_rule) = joined.lines().find(|l| l.contains(':')) else {
        return Vec::new();
    };
    // Find first unescaped `: ` or trailing `:`.
    let bytes = first_rule.as_bytes();
    let mut colon_idx = None;
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            i += 2;
            continue;
        }
        if bytes[i] == b':' {
            // Skip Windows drive letter like C:\...
            if i == 1 && bytes[0].is_ascii_alphabetic() {
                i += 1;
                continue;
            }
            colon_idx = Some(i);
            break;
        }
        i += 1;
    }
    let Some(ci) = colon_idx else {
        return Vec::new();
    };
    let rest = &first_rule[ci + 1..];
    let mut deps = Vec::new();
    let mut cur = String::new();
    let mut chars = rest.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            if let Some(&next) = chars.peek() {
                if next == ' ' || next == '#' || next == '\\' || next == ':' {
                    cur.push(chars.next().unwrap());
                    continue;
                }
            }
            cur.push(ch);
        } else if ch.is_ascii_whitespace() {
            if !cur.is_empty() {
                deps.push(std::mem::take(&mut cur));
            }
        } else {
            cur.push(ch);
        }
    }
    if !cur.is_empty() {
        deps.push(cur);
    }
    deps
}

fn escape_makefile_token(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            ' ' | '#' | ':' => {
                out.push('\\');
                out.push(ch);
            }
            '$' => out.push_str("$$"),
            _ => out.push(ch),
        }
    }
    out
}

fn render_makefile_depfile(parsed: &ParsedCompile, dep_paths: &[String]) -> String {
    let mut targets = Vec::new();
    let mut i = 0usize;
    while i < parsed.dep_target_flags.len() {
        let flag = &parsed.dep_target_flags[i];
        if let Some(val) = parsed.dep_target_flags.get(i + 1) {
            if flag == "-MQ" {
                targets.push(escape_makefile_token(val));
            } else {
                targets.push(val.clone());
            }
        }
        i += 2;
    }
    if targets.is_empty() {
        targets.push(escape_makefile_token(&parsed.output_spelling));
    }
    let escaped_deps: Vec<String> = dep_paths.iter().map(|d| escape_makefile_token(d)).collect();
    let mut out = format!("{}: {}\n", targets.join(" "), escaped_deps.join(" "));
    if parsed.dep_flags.iter().any(|f| f == "-MP") {
        // Emit phony targets for headers (skip index 0 which is the primary source file).
        for dep in escaped_deps.iter().skip(1) {
            out.push_str(dep);
            out.push_str(":\n");
        }
    }
    out
}

fn store_direct_manifest(
    pool: &ObjectPool,
    db: &ProjectDb,
    input_file: &Path,
    canonical_args: &[String],
    cwd: &Path,
    direct_key: &str,
    action_key: &str,
    dep_paths: &[String],
) -> Result<()> {
    let abs_input = resolve_under(cwd, input_file);
    let canon_input = fs::canonicalize(&abs_input).unwrap_or(abs_input);
    let search_dirs = extract_include_search_dirs(input_file, canonical_args, cwd);

    let mut headers = Vec::new();
    let mut shadow_set = std::collections::BTreeSet::new();

    for dep in dep_paths {
        let dep_path = PathBuf::from(dep);
        let abs = if dep_path.is_absolute() {
            dep_path
        } else {
            cwd.join(dep_path)
        };
        let canon = fs::canonicalize(&abs).unwrap_or(abs);
        if canon == canon_input {
            continue;
        }
        let Ok(digest) = hash_file_blake3_cached(&canon) else {
            return Ok(());
        };
        // Compute shadow probes in all earlier include search directories so a newly created
        // header earlier in `-I` order ALWAYS invalidates Direct Mode (`#461` Case 3a).
        // Check EVERY matching search_dir (not just the first, because `source_dir` at index 0
        // may be an ancestor of a later `-I` directory like `-I first -I second`).
        let mut matched_any = false;
        for (idx, sdir) in search_dirs.iter().enumerate() {
            if let Ok(rel) = canon.strip_prefix(sdir) {
                matched_any = true;
                for earlier in &search_dirs[..idx] {
                    shadow_set.insert(earlier.join(rel).to_string_lossy().to_string());
                }
            }
        }
        if !matched_any {
            if let Some(fname) = canon.file_name() {
                for sdir in &search_dirs {
                    shadow_set.insert(sdir.join(fname).to_string_lossy().to_string());
                }
            }
        }
        headers.push((canon.to_string_lossy().to_string(), digest));
    }

    let manifest = DirectManifest {
        action_key: action_key.to_string(),
        headers,
        shadow_probes: shadow_set.into_iter().collect(),
        dep_paths: dep_paths.to_vec(),
    };
    let bytes = serde_json::to_vec(&manifest)?;
    let oid = pool.put_blob(&bytes)?;
    upsert_action_row(db, direct_key, &oid, bytes.len() as i64)?;
    Ok(())
}

fn try_direct_mode_hit(
    pool: &ObjectPool,
    db: &ProjectDb,
    parsed: &ParsedCompile,
    direct_key: &str,
    ctx: &ActionExecCtx,
    remote: Option<&dyn ActionCacheRemote>,
) -> Result<Option<ActionExecOutcome>> {
    let Some(manifest_oid) = lookup_action_oid(db, direct_key)? else {
        return Ok(None);
    };
    let Ok(manifest_raw) = pool.get_blob(&manifest_oid) else {
        return Ok(None);
    };
    let Ok(manifest) = serde_json::from_slice::<DirectManifest>(&manifest_raw) else {
        return Ok(None);
    };

    // 1. Verify no shadow header appeared earlier in include search order (`#461` Case 3a).
    for probe in &manifest.shadow_probes {
        if Path::new(probe).exists() {
            return Ok(None);
        }
    }

    // 2. Verify content BLAKE3 of every included header (`#461` Case 5: mtime-restored edits!).
    for (hpath, expected_hex) in &manifest.headers {
        let Ok(actual_hex) = hash_file_blake3_cached(Path::new(hpath)) else {
            return Ok(None);
        };
        if &actual_hex != expected_hex {
            return Ok(None);
        }
    }

    // 3. Direct manifest verified! Resolve compiled `.o` from local L1 or remote peer.
    let key = manifest.action_key;
    let abs_output = resolve_under(&ctx.cwd, &parsed.output_file);
    if let Some(oid) = lookup_action_oid(db, &key)? {
        if let Ok(raw) = pool.get_blob(&oid) {
            if let Ok(obj_bytes) = decode_artifact(&raw) {
                write_output_file_atomic(&abs_output, &obj_bytes)?;
                if let Some(ref dep_dest) = parsed.dep_file {
                    let dep_text = render_makefile_depfile(parsed, &manifest.dep_paths);
                    write_output_file_atomic(&resolve_under(&ctx.cwd, dep_dest), dep_text.as_bytes())?;
                }
                let now = now_unix();
                let _ = db.write(|tx| {
                    tx.execute(
                        "UPDATE action_cache SET last_used_at = ?1 WHERE key IN (?2, ?3)",
                        params![now, &key, direct_key],
                    )?;
                    Ok(())
                });
                let _ = bump_counter(db, CounterKind::DirectHit);
                return Ok(Some(ActionExecOutcome::Hit { key, object_id: oid }));
            }
        }
    }

    if let Some(rem) = remote {
        match rem.get_action(&key) {
            RemoteActionGet::Hit(expected_oid, raw) => {
                if let Ok(obj_bytes) = decode_artifact(&raw) {
                    if let Ok(stored_oid) = pool.put_blob(&raw) {
                        if stored_oid == expected_oid {
                            write_output_file_atomic(&abs_output, &obj_bytes)?;
                            if let Some(ref dep_dest) = parsed.dep_file {
                                let dep_text = render_makefile_depfile(parsed, &manifest.dep_paths);
                                write_output_file_atomic(
                                    &resolve_under(&ctx.cwd, dep_dest),
                                    dep_text.as_bytes(),
                                )?;
                            }
                            upsert_action_row(db, &key, &stored_oid, raw.len() as i64)?;
                            let _ = bump_counter(db, CounterKind::DirectRemoteHit);
                            return Ok(Some(ActionExecOutcome::Hit {
                                key,
                                object_id: stored_oid,
                            }));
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

    Ok(None)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct CachedCompilerDigest {
    len: u64,
    mtime_secs: u64,
    mtime_nanos: u32,
    blake3: String,
    #[serde(default)]
    version_output: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct CachedProfileDigest {
    dev: u64,
    ino: u64,
    size: u64,
    mtime_secs: i64,
    mtime_nanos: u32,
    #[serde(default)]
    ctime_secs: i64,
    #[serde(default)]
    ctime_nanos: i64,
    blake3: String,
}

/// Racy-safe BLAKE3 digest for large read-only PGO profile files (`.profdata`, `.afdo`, etc.).
/// Uses a two-tier memo on Unix: process-local memory cache (instant in `cc.sock` daemon mode)
/// and `profile_digests.json` alongside `meta.sqlite` (avoids re-hashing 300+ MiB `.profdata`
/// across daemonless `layr-cc` invocations). Keys include kernel `ctime` (`ctime_secs`,
/// `ctime_nanos`) in addition to `(dev, ino, size, mtime)` so even equal-length in-place
/// edits with a restored mtime invalidate immediately, and always re-hashes inside the 1-second
/// racy window for both `mtime` and `ctime`. On non-Unix platforms without reliable `ctime`,
/// always re-hashes conservatively. Returns `None` for non-files (e.g. directories).
fn profile_input_digest(db: &ProjectDb, path: &Path) -> Option<String> {
    static MEM_CACHE: OnceLock<
        std::sync::RwLock<std::collections::HashMap<PathBuf, (FileStatKey, String)>>,
    > = OnceLock::new();

    let canon = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let meta = fs::metadata(&canon).ok()?;
    if !meta.is_file() {
        return None;
    }
    let stat_key = file_stat_key(&meta);
    let now = now_unix();
    #[cfg(unix)]
    let safe_to_cache = stat_key.mtime_secs > 0
        && stat_key.mtime_secs.saturating_add(1) < now
        && stat_key.ctime_secs > 0
        && stat_key.ctime_secs.saturating_add(1) < now;
    #[cfg(not(unix))]
    let safe_to_cache = false;

    let mem = MEM_CACHE.get_or_init(|| std::sync::RwLock::new(std::collections::HashMap::new()));
    if safe_to_cache {
        if let Ok(guard) = mem.read() {
            if let Some((cached_key, cached_hex)) = guard.get(&canon) {
                if *cached_key == stat_key {
                    return Some(cached_hex.clone());
                }
            }
        }
    }

    let cache_path = db.path().with_file_name(PROFILE_DIGESTS_FILE_NAME);
    let path_key = canon.to_string_lossy().to_string();
    if safe_to_cache {
        let map: BTreeMap<String, CachedProfileDigest> = fs::read_to_string(&cache_path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        if let Some(entry) = map.get(&path_key) {
            if entry.dev == stat_key.dev
                && entry.ino == stat_key.ino
                && entry.size == stat_key.size
                && entry.mtime_secs == stat_key.mtime_secs
                && entry.mtime_nanos == stat_key.mtime_nanos
                && entry.ctime_secs == stat_key.ctime_secs
                && entry.ctime_nanos == stat_key.ctime_nanos
            {
                if let Ok(mut guard) = mem.write() {
                    if guard.len() >= 1024 {
                        guard.clear();
                    }
                    guard.insert(canon, (stat_key, entry.blake3.clone()));
                }
                return Some(entry.blake3.clone());
            }
        }
    }

    let digest = hash_file_blake3(&canon).ok()?;
    if safe_to_cache {
        if let Ok(mut guard) = mem.write() {
            if guard.len() >= 1024 {
                guard.clear();
            }
            guard.insert(canon, (stat_key.clone(), digest.clone()));
        }
        let lock = PROFILE_DIGESTS_LOCK.get_or_init(|| Mutex::new(()));
        if let Ok(_guard) = lock.lock() {
            let mut map: BTreeMap<String, CachedProfileDigest> = fs::read_to_string(&cache_path)
                .ok()
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or_default();
            map.insert(
                path_key,
                CachedProfileDigest {
                    dev: stat_key.dev,
                    ino: stat_key.ino,
                    size: stat_key.size,
                    mtime_secs: stat_key.mtime_secs,
                    mtime_nanos: stat_key.mtime_nanos,
                    ctime_secs: stat_key.ctime_secs,
                    ctime_nanos: stat_key.ctime_nanos,
                    blake3: digest.clone(),
                },
            );
            if let Ok(bytes) = serde_json::to_vec(&map) {
                let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
                let tmp = cache_path.with_extension(format!("tmp.{}.{seq}", std::process::id()));
                if fs::write(&tmp, bytes).is_ok() {
                    if fs::rename(&tmp, &cache_path).is_err() {
                        let _ = fs::remove_file(&tmp);
                    }
                } else {
                    let _ = fs::remove_file(&tmp);
                }
            }
        }
    }
    Some(digest)
}

fn is_native_executable_binary(path: &Path) -> bool {
    use std::io::Read;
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

fn resolve_compiler_on_path(compiler: &str, cwd: &Path) -> Option<PathBuf> {
    let p = Path::new(compiler);
    if p.components().count() > 1 || p.is_absolute() {
        let abs = resolve_under(cwd, p);
        return abs.is_file().then(|| fs::canonicalize(&abs).unwrap_or(abs));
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

#[derive(Clone, Debug, PartialEq, Eq)]
struct FileStatKey {
    dev: u64,
    ino: u64,
    size: u64,
    mtime_secs: i64,
    mtime_nanos: u32,
    ctime_secs: i64,
    ctime_nanos: i64,
}

fn file_stat_key(meta: &fs::Metadata) -> FileStatKey {
    let (mtime_secs, mtime_nanos) = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| (d.as_secs() as i64, d.subsec_nanos()))
        .unwrap_or((0, 0));
    #[cfg(unix)]
    let (dev, ino, ctime_secs, ctime_nanos) = {
        use std::os::unix::fs::MetadataExt;
        (meta.dev(), meta.ino(), meta.ctime(), meta.ctime_nsec())
    };
    #[cfg(not(unix))]
    let (dev, ino, ctime_secs, ctime_nanos) = (0u64, 0u64, 0i64, 0i64);
    FileStatKey {
        dev,
        ino,
        size: meta.len(),
        mtime_secs,
        mtime_nanos,
        ctime_secs,
        ctime_nanos,
    }
}

/// Racy-safe process-local `(dev, ino, size, mtime)` -> BLAKE3 cache for header files.
/// In long-lived `layr` daemons (`cc.sock`), this avoids re-reading and hashing hundreds of
/// unchanged SDK/project headers on every `layr-cc` hit while always re-hashing any file whose
/// mtime is within the 1-second racy window (`mtime + 1 >= now`).
fn hash_file_blake3_cached(path: &Path) -> Result<String> {
    static CACHE: OnceLock<std::sync::RwLock<std::collections::HashMap<PathBuf, (FileStatKey, String)>>> =
        OnceLock::new();
    let cache = CACHE.get_or_init(|| std::sync::RwLock::new(std::collections::HashMap::new()));

    let meta = fs::metadata(path)?;
    let key = file_stat_key(&meta);
    let now = now_unix();
    let safe_to_cache = key.mtime_secs > 0 && key.mtime_secs.saturating_add(1) < now;

    if safe_to_cache {
        if let Ok(guard) = cache.read() {
            if let Some((cached_key, cached_hex)) = guard.get(path) {
                if *cached_key == key {
                    return Ok(cached_hex.clone());
                }
            }
        }
    }

    let hex_digest = hash_file_blake3(path)?;
    if safe_to_cache {
        if let Ok(mut guard) = cache.write() {
            if guard.len() >= 65_536 {
                guard.clear();
            }
            guard.insert(path.to_path_buf(), (key, hex_digest.clone()));
        }
    }
    Ok(hex_digest)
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

fn probe_compiler_version_live(
    compiler: &str,
    cwd: &Path,
    env: &BTreeMap<String, String>,
) -> Option<String> {
    let mut cmd = Command::new(compiler);
    cmd.current_dir(cwd);
    for &var in CODEGEN_ENV_VARS {
        if let Some(val) = env.get(var) {
            cmd.env(var, val);
        } else {
            cmd.env_remove(var);
        }
    }
    let out = cmd.arg("--version").output().ok()?;
    if !out.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    if !stdout.trim().is_empty() {
        Some(stdout.trim().to_string())
    } else if !stderr.trim().is_empty() {
        Some(stderr.trim().to_string())
    } else {
        None
    }
}

/// Content-addressed compiler fingerprint (`blake3:<hex>\n<--version>`).
/// For native ELF/Mach-O/PE compiler binaries, memoizes both BLAKE3 and `--version` output by
/// `(canon_path, len, mtime_secs, mtime_nanos)` so repeated `layr-cc` invocations spawn ZERO
/// `--version` subprocesses; wrapper scripts are always probed live.
fn compiler_version_fingerprint(
    db: &ProjectDb,
    compiler: &str,
    cwd: &Path,
    env: &BTreeMap<String, String>,
) -> Option<String> {
    let Some(resolved) = resolve_compiler_on_path(compiler, cwd) else {
        let combined = probe_compiler_version_live(compiler, cwd, env)?;
        return Some(format!("{compiler}\n{combined}"));
    };
    let Ok(meta) = fs::metadata(&resolved) else {
        let combined = probe_compiler_version_live(compiler, cwd, env)?;
        return Some(format!("{compiler}\n{combined}"));
    };
    let len = meta.len();
    let (mtime_secs, mtime_nanos) = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| (d.as_secs(), d.subsec_nanos()))
        .unwrap_or((0, 0));
    let is_native = is_native_executable_binary(&resolved);

    let cache_path = db.path().with_file_name(COMPILER_DIGESTS_FILE_NAME);
    let path_key = resolved.to_string_lossy().to_string();
    let mut map: std::collections::BTreeMap<String, CachedCompilerDigest> =
        fs::read_to_string(&cache_path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();

    if let Some(entry) = map.get(&path_key).cloned() {
        if entry.len == len
            && entry.mtime_secs == mtime_secs
            && entry.mtime_nanos == mtime_nanos
        {
            if is_native {
                if let Some(ref cached_ver) = entry.version_output {
                    return Some(format!("blake3:{}\n{cached_ver}", entry.blake3));
                }
            }
            let combined = probe_compiler_version_live(compiler, cwd, env)?;
            if is_native {
                let mut updated = entry.clone();
                updated.version_output = Some(combined.clone());
                map.insert(path_key, updated);
                if let Ok(bytes) = serde_json::to_vec(&map) {
                    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
                    let tmp = cache_path.with_extension(format!("tmp.{}.{seq}", std::process::id()));
                    if fs::write(&tmp, bytes).is_ok() {
                        let _ = fs::rename(&tmp, &cache_path);
                    }
                }
            }
            return Some(format!("blake3:{}\n{combined}", entry.blake3));
        }
    }

    let combined = probe_compiler_version_live(compiler, cwd, env)?;
    let identity = match hash_file_blake3(&resolved) {
        Ok(digest) => {
            map.insert(
                path_key,
                CachedCompilerDigest {
                    len,
                    mtime_secs,
                    mtime_nanos,
                    blake3: digest.clone(),
                    version_output: if is_native {
                        Some(combined.clone())
                    } else {
                        None
                    },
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
    };
    Some(format!("{identity}\n{combined}"))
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
    DirectHit,
    RemoteHit,
    DirectRemoteHit,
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
        CounterKind::DirectHit => {
            c.hits += 1;
            c.direct_hits += 1;
        }
        CounterKind::RemoteHit => {
            c.hits += 1;
            c.remote_hits += 1;
        }
        CounterKind::DirectRemoteHit => {
            c.hits += 1;
            c.direct_hits += 1;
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
