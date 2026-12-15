//! Optional compact C/C++ compiler action cache (`layr-cc` multicall wrapper, ADR-0006).
//!
//! Strictly scoped to cacheable single-file C/C++ compilations (`clang`, `clang++`, `cc`,
//! `c++`, `gcc`, `g++` with `-c` and `-o <out>`). Everything else — including linking,
//! multi-file invocations, assembly, and all Rust (`rustc`/`cargo`) commands — passes through
//! transparently to the real tool.
//!
//! Response files with simple whitespace-separated arguments use preprocessed hits only.
//! Quoting, escapes and nested response files are left to the compiler.
//!
//! Soundness invariants (cf. `ifdotpy/layr#461`):
//! - Direct mode validates the complete `-MD` dependency list, including system headers.
//! - Replays the compiler's own depfile for the requested flags and target. In particular,
//!   `-MMD` omits system headers from the caller's file, never from validation.
//! - Keys on the driver spelling, executable digest and `--version` output,
//!   invocation `cwd`, exact source spelling (for `__FILE__` and DWARF debug info),
//!   codegen-affecting env vars, canonical flags, preprocessed bytes and raw dependency contents.
//! - Passes through transparently on any preprocessor failure, empty/failed `--version`,
//!   or non-deterministic `__DATE__`/`__TIME__`/`__TIMESTAMP__` macro usage.

use crate::adapters::clang;
use crate::cache_common::{
    is_native_executable_binary, lookup_action_oid, read_json_counters, run_passthrough,
    update_json_counters, upsert_action_row, write_json_counters, ResponseFiles,
};
use crate::digest_cache::{file_stat_key, hash_file_blake3, hash_file_blake3_cached, FileStatKey};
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
    /// Passthrough count per reason, such as `unsupported flag -fexample`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    passthrough_reasons: BTreeMap<String, u64>,
}

/// Distinct passthrough reasons kept in the stats file. Later reasons count as `other`.
const MAX_PASSTHROUGH_REASONS: usize = 100;
const OTHER_PASSTHROUGH_REASON: &str = "other";
/// Set to `1` to print `layr-cc: passthrough: <reason>` on stderr for each uncached command.
pub const EXPLAIN_ENV: &str = "LAYR_CC_EXPLAIN";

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
    #[serde(default)]
    pub passthrough_reasons: BTreeMap<String, u64>,
    pub stored_entries: usize,
    pub stored_bytes: u64,
}

/// Print the passthrough reason when `LAYR_CC_EXPLAIN=1` is set in the compiler's environment.
pub fn explain_passthrough(reason: &str) {
    if std::env::var(EXPLAIN_ENV).is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true")) {
        eprintln!("layr-cc: passthrough: {reason}");
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct DirectManifest {
    action_key: String,
    /// `(resolved_header_path, content_blake3_hex)` for every included header.
    headers: Vec<(String, String)>,
    /// Other possible header paths that must not exist (prevents `#461` Case 3a).
    shadow_probes: Vec<String>,
    framework_search: Option<Box<clang::Search>>,
    /// The caller's exact dependency output, including targets and -MP phony rules.
    depfile: Option<String>,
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

struct TempFileGuard(PathBuf);

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// Explicit execution context so `ActionCache` can run safely both in-process and inside
/// a long-lived `layr` daemon serving multiple concurrent `layr-cc` clients from different cwds.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ActionExecCtx {
    pub cwd: PathBuf,
    // A daemon/client pair must agree on capturing the include environment,
    // including development builds with the same package version.
    #[serde(rename = "codegen_env_v2")]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub disable_direct: bool,
}

pub const CODEGEN_ENV_VARS: &[&str] = &[
    "PATH",
    "SDKROOT",
    "DEVELOPER_DIR",
    "MACOSX_DEPLOYMENT_TARGET",
    "IPHONEOS_DEPLOYMENT_TARGET",
    "ZERO_AR_DATE",
    "SOURCE_DATE_EPOCH",
    "GCC_EXEC_PREFIX",
    "COMPILER_PATH",
    "CPATH",
    "C_INCLUDE_PATH",
    "CPLUS_INCLUDE_PATH",
    "OBJC_INCLUDE_PATH",
    "OBJCPLUS_INCLUDE_PATH",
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
    #[serde(default)]
    response_files: ResponseFiles,
    pub action_key: String,
    pub direct_key: String,
    pub cwd: PathBuf,
    pub input_file: PathBuf,
    pub output_file: PathBuf,
    pub canonical_args: Vec<String>,
    pub dep_paths: Option<Vec<String>>,
    #[serde(default)]
    framework_search: Option<Box<clang::Search>>,
    #[serde(default)]
    depfile: Option<String>,
}

#[derive(Clone, Debug)]
pub enum ActionLookupOutcome {
    Hit { key: String, object_id: ObjectId },
    Miss(PreparedCompileMiss),
    /// The command runs uncached. `reason` names the first obstacle, such as an unsupported flag.
    Passthrough { reason: String },
}

fn passthrough(db: &ProjectDb, reason: String) -> Result<ActionLookupOutcome> {
    let _ = bump_counter(db, CounterKind::Passthrough(&reason));
    Ok(ActionLookupOutcome::Passthrough { reason })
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

        let parsed = match parse_cacheable_compile(db, compiler, compiler_args, &ctx.cwd) {
            Ok(parsed) => parsed,
            Err(reason) => return passthrough(db, reason),
        };

        let abs_input = resolve_under(&ctx.cwd, &parsed.input_file);
        let raw_source = fs::read(&abs_input)
            .with_context(|| format!("read input source {}", abs_input.display()))?;
        if contains_time_macro(&raw_source) {
            return passthrough(db, "source uses __DATE__, __TIME__ or __TIMESTAMP__".into());
        }

        let Some(version) = compiler_version_fingerprint(db, compiler, &ctx.cwd, &ctx.env) else {
            return passthrough(db, "compiler --version failed".into());
        };

        // argv[0] selects the language and ABI even when clang and clang++
        // resolve to the same executable and report identical versions.
        let version = format!("{compiler}\0{version}");

        let frameworks = clang::frameworks(&parsed.canonical_args);
        let direct = !ctx.disable_direct && parsed.response_files.is_empty()
            && (!frameworks || clang::supported(&parsed.canonical_args));
        let source_hash = blake3::hash(&raw_source);
        let direct_key = compute_direct_key(&version, &parsed, &source_hash, ctx);
        if direct && let Some(ActionExecOutcome::Hit { key, object_id }) =
            try_direct_mode_hit(pool, db, &parsed, &direct_key, ctx, remote)?
        {
            return Ok(ActionLookupOutcome::Hit { key, object_id });
        }

        // A depfile cannot list unsuccessful __has_include probes.
        let eligible = direct && !has_include_probe(&raw_source, frameworks);
        // Keep the preprocessed key identical for response files and plain argv.
        let Some(pp) = run_preprocessor(compiler, &parsed, ctx, frameworks) else {
            return passthrough(db, "preprocessor failed".into());
        };
        let Some(key) = compute_action_key(&version, &parsed, &pp, &source_hash, ctx) else {
            return passthrough(db, "dependency list unreadable".into());
        };
        let framework_search = if eligible && frameworks {
            clang::trace(
                &ctx.cwd, &parsed.input_file, &pp.dependencies, &pp.stdout, &pp.stderr, ctx.env.get("SDKROOT").map(String::as_str),
            ).map(Box::new)
        } else {
            None
        };
        let deps = (eligible && (!frameworks || framework_search.is_some())).then_some(pp.dependencies);
        let prepared = PreparedCompileMiss {
            response_files: parsed.response_files,
            action_key: key.clone(),
            direct_key,
            cwd: ctx.cwd.clone(),
            input_file: parsed.input_file,
            output_file: parsed.output_file,
            canonical_args: parsed.canonical_args,
            dep_paths: deps,
            framework_search,
            depfile: parsed.dep_file.as_ref().map(|_| pp.depfile),
        };
        let restore = |obj_bytes: &[u8]| -> Result<()> {
            if let (Some(dest), Some(text)) = (&parsed.dep_file, &prepared.depfile) {
                write_output_file_atomic(&resolve_under(&ctx.cwd, dest), text.as_bytes())?;
            }
            write_output_file_atomic(&resolve_under(&ctx.cwd, &prepared.output_file), obj_bytes)?;
            let _ = store_direct_manifest(pool, db, &prepared);
            Ok(())
        };

        // 1. Lookup in local `action_cache`
        if let Some(oid) = lookup_action_oid(db, &key)? {
            if let Ok(raw) = pool.get_blob(&oid) {
                if let Ok(obj_bytes) = decode_artifact(&raw) {
                    restore(&obj_bytes)?;
                    let now = now_unix();
                    let _ = db.write(|tx| {
                        tx.execute(
                            "UPDATE action_cache SET last_used_at = ?1 WHERE key = ?2",
                            params![now, &key],
                        )?;
                        Ok(())
                    });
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
                                restore(&obj_bytes)?;
                                upsert_action_row(db, &key, &stored_oid, raw.len() as i64)?;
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

        Ok(ActionLookupOutcome::Miss(prepared))
    }

    /// Phase 2 (daemon-safe): store the compiled `.o` locally + record Direct Mode manifest.
    /// Returns `Some((key, oid, payload))` for the caller/daemon to push to remote peers.
    pub fn store_prepared(
        pool: &ObjectPool,
        db: &ProjectDb,
        prepared: &PreparedCompileMiss,
    ) -> Result<Option<(String, ObjectId, Vec<u8>)>> {
        let _ = bump_counter(db, CounterKind::Miss);
        if !prepared.response_files.unchanged() {
            return Ok(None);
        }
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
        let _ = store_direct_manifest(pool, db, prepared);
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
            ActionLookupOutcome::Passthrough { reason } => {
                explain_passthrough(&reason);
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
            passthrough_reasons: counters.passthrough_reasons,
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
    response_files: ResponseFiles,
    input_file: PathBuf,
    output_file: PathBuf,
    output_spelling: String,
    dep_file: Option<PathBuf>,
    dep_flags: Vec<String>,
    dep_target_flags: Vec<String>,
    explicit_compilation_dir: bool,
    /// Original spellings of content-keyed file flags. The compiler names these
    /// files in the depfile, so a direct hit must match them too.
    content_paths: Vec<String>,
    recorded_args: Option<Vec<String>>,
    canonical_args: Vec<String>,
    preprocess_args: Vec<String>,
}

struct PreprocessResult {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    depfile: String,
    dependencies: Vec<String>,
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

fn is_clang_driver(compiler: &str) -> bool {
    Path::new(compiler).file_name().and_then(|s| s.to_str()).is_some_and(|base| base.starts_with("clang"))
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
    )
}

// A hit can reproduce one object and its optional dependency file. Keep the
// supported flag set explicit: new compiler modes can write other files or
// skip writing the object altogether (e.g. split DWARF or syntax checks).
fn object_only_flag(arg: &str) -> bool {
    matches!(arg,
        "-g" | "-g0" | "-g1" | "-g2" | "-g3" | "-gline-tables-only" | "-ggdb"
        | "-O" | "-O0" | "-O1" | "-O2" | "-O3" | "-Os" | "-Oz" | "-Og" | "-Ofast"
        | "-fPIC" | "-fpic" | "-fPIE" | "-fpie" | "-fno-exceptions" | "-fno-rtti"
        | "-ffunction-sections" | "-fdata-sections" | "-fno-omit-frame-pointer"
        | "-fvisibility-inlines-hidden" | "-fno-strict-aliasing" | "-fno-common"
        | "-fcolor-diagnostics" | "-fno-color-diagnostics" | "-fno-math-errno"
        | "-frecord-command-line" | "-frecord-gcc-switches" | "-grecord-command-line"
        | "-gno-record-command-line" | "-gno-record-gcc-switches" | "-fno-record-command-line"
        | "-fno-record-gcc-switches" | "-grecord-gcc-switches"
        | "-pthread" | "-pipe" | "-pedantic" | "-pedantic-errors" | "-w"
        | "-nostdinc" | "-nostdinc++" | "-m32" | "-m64"
        | "-Wall" | "-Wextra" | "-Wpedantic" | "-Werror"
        // Code generation and diagnostics only. Each flag is in the key as written.
        | "-fno-delete-null-pointer-checks" | "-fno-strict-overflow" | "-fno-ident"
        | "-fstack-protector" | "-fstack-protector-strong" | "-fstack-protector-all"
        | "-fno-stack-protector" | "-fmerge-all-constants" | "-fno-lifetime-dse"
        | "-fcomplete-member-pointers" | "-fdiagnostics-show-inlining-chain" | "-mno-outline"
        // Opposite forms of the flags above. The last one wins in the compiler, so the key
        // keeps every flag in command order.
        | "-fexceptions" | "-frtti" | "-fstrict-aliasing" | "-fcommon" | "-fomit-frame-pointer"
        | "-fno-function-sections" | "-fno-data-sections" | "-fno-visibility-inlines-hidden"
        | "-fmath-errno" | "-fdelete-null-pointer-checks" | "-fstrict-overflow" | "-fident"
        | "-fno-merge-all-constants" | "-flifetime-dse" | "-fno-complete-member-pointers"
        | "-fno-diagnostics-show-inlining-chain" | "-moutline"
        | "-fno-PIC" | "-fno-pic" | "-fno-PIE" | "-fno-pie"
        // Objective-C language and code generation modes. Each flag is in the key as written.
        | "-fno-objc-weak" | "-fno-blocks" | "-fobjc-arc" | "-fno-objc-arc" | "-fobjc-weak" | "-fblocks"
        | "-fobjc-arc-exceptions" | "-fno-objc-arc-exceptions"
    )
        || ["-D", "-U", "-I", "-F", "-iframework", "-isystem", "-iquote", "-idirafter", "-std=", "-stdlib=",
            "--target=", "--sysroot=", "-march=", "-mcpu=", "-mtune=", "-fvisibility=",
            "-fdebug-prefix-map=", "-ffile-prefix-map=", "-fmacro-prefix-map=", "-gdwarf-"]
            .iter().any(|prefix| arg.starts_with(prefix))
        || warning_flag(arg)
        || object_only_value_flag(arg)
}

// `-Wa,`, `-Wl,` and `-Wp,` pass options to other tools and always contain a
// comma. Other `-W` options only change diagnostics, and errors are never stored.
fn warning_flag(arg: &str) -> bool {
    arg.strip_prefix("-W").is_some_and(|name| {
        !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'=' | b'+' | b'#' | b'.'))
    })
}

// UBSan checks change only code generation. A default ignorelist they load
// (`ubsan_ignorelist.txt`) is in the full `-M` dependency list, which the key
// always uses, even when the caller asks for `-MMD`.
const UBSAN_CHECKS: &[&str] = &[
    "undefined", "integer", "bounds", "nullability", "alignment", "array-bounds", "bool", "builtin",
    "enum", "float-cast-overflow", "float-divide-by-zero", "implicit-conversion",
    "implicit-integer-truncation", "implicit-integer-sign-change", "integer-divide-by-zero",
    "local-bounds", "nonnull-attribute", "null", "nullability-arg", "nullability-assign",
    "nullability-return", "object-size", "pointer-overflow", "return", "returns-nonnull-attribute",
    "shift", "shift-base", "shift-exponent", "signed-integer-overflow", "unreachable",
    "unsigned-integer-overflow", "unsigned-shift-base", "vla-bound",
];

fn object_only_value_flag(arg: &str) -> bool {
    let Some((flag, value)) = arg.split_once('=') else { return false };
    match flag {
        "-ffp-contract" => matches!(value, "on" | "off" | "fast" | "fast-honor-pragmas"),
        "-ftrivial-auto-var-init" => matches!(value, "uninitialized" | "pattern" | "zero"),
        "-mmacos-version-min" | "-mmacosx-version-min" => {
            !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit() || b == b'.')
        }
        "-fsanitize" | "-fsanitize-trap" | "-fsanitize-ignore-for-ubsan-feature" => {
            value.split(',').all(|check| UBSAN_CHECKS.contains(&check))
        }
        // Names the module that the source belongs to. Without -fmodules or a
        // module map flag (neither is accepted), Clang reads no module maps.
        "-fmodule-name" => !value.is_empty(),
        // Used only when the compiler crashes, and a failed compile is never stored.
        // Still in the key as written; Chromium uses one relative path for every out-dir.
        "-fcrash-diagnostics-dir" => !value.is_empty(),
        _ => false,
    }
}

// `-mllvm` takes one LLVM option as the next argument. Accept only options that
// tune code generation. Others can write files or print pass output.
fn mllvm_option(value: &str) -> bool {
    ["-instcombine-lower-dbg-declare=", "-split-threshold-for-reg-with-hint="].iter().any(|prefix| {
        value.strip_prefix(prefix).is_some_and(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_alphanumeric()))
    })
}

// Front-end options accepted after -Xclang. -sys-header-deps (GN
// system_headers_in_deps) adds system headers to the -MMD depfile and does not
// change the object. The preprocessor run gets it too, so the stored depfile is
// the one the compiler writes.
fn xclang_option(value: &str) -> bool {
    value == "-sys-header-deps"
}

// Flags that name a file the compiler reads. The key holds the file's
// contents, so two checkouts with the same file share objects.
fn content_flag_prefix(flag: &str) -> Option<(&'static str, &str)> {
    ["--warning-suppression-mappings=", "-fsanitize-ignorelist=", "-fsanitize-blacklist="]
        .into_iter()
        .find_map(|prefix| flag.strip_prefix(prefix).filter(|rest| !rest.is_empty()).map(|rest| (prefix, rest)))
}

// Languages that compile to one object, as selected by -x.
fn supported_language(lang: &str) -> bool {
    matches!(lang, "c" | "c++" | "objective-c" | "objective-c++" | "none")
}

fn unsupported(flag: &str) -> String {
    const MAX: usize = 120;
    let end = (0..=MAX.min(flag.len())).rev().find(|&i| flag.is_char_boundary(i)).unwrap_or(0);
    let tail = if end < flag.len() { "..." } else { "" };
    format!("unsupported flag {}{tail}", &flag[..end])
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
) -> Result<ParsedCompile, String> {
    if !is_supported_cc_binary(compiler) {
        return Err("not a C/C++ compiler driver".into());
    }

    let (args, response_files) = ResponseFiles::expand(args, cwd, |text| {
        // GCC and Clang agree on space, tab, CR and LF, but not VT, FF or quoting rules.
        if text.contains(['"', '\'', '\\', '\x0b', '\x0c']) {
            return None;
        }
        Some(text.split_ascii_whitespace().collect())
    })
    .ok_or("unsupported response file")?;
    let value = |i: usize| args.get(i + 1).ok_or_else(|| format!("flag {} without a value", args[i]));
    let mut has_c = false;
    let mut explicit_compilation_dir = false;
    let mut output_file: Option<PathBuf> = None;
    let mut output_spelling: Option<String> = None;
    let mut dep_file: Option<PathBuf> = None;
    let mut has_md = false;
    let mut dep_flags: Vec<String> = Vec::new();
    let mut dep_target_flags: Vec<String> = Vec::new();
    let mut input_file = None;
    let mut canonical_args: Vec<String> = Vec::new();
    let mut preprocess_args: Vec<String> = Vec::new();
    let mut content_paths: Vec<String> = Vec::new();

    let mut i = 0usize;
    while i < args.len() {
        let a = &args[i];
        // A read-only profile is a separate compiler input. Its spelling
        // is covered by recorded_args whenever it can appear in the object.
        if let Some((prefix, raw_path)) = profile_use_flag_prefix(a) {
            let abs = resolve_under(cwd, Path::new(raw_path));
            let digest = profile_input_digest(db, &abs).ok_or_else(|| format!("unreadable file in {prefix}"))?;
            canonical_args.push(format!("{prefix}blake3:{digest}"));
            i += 1;
            continue;
        }
        // The compiler also reads these files. Key their contents, and keep the
        // original spelling for -E so the replayed depfile names the same files.
        if let Some((prefix, raw_path)) = content_flag_prefix(a) {
            let abs = resolve_under(cwd, Path::new(raw_path));
            let digest = profile_input_digest(db, &abs).ok_or_else(|| format!("unreadable file in {prefix}"))?;
            canonical_args.push(format!("{prefix}blake3:{digest}"));
            preprocess_args.push(a.clone());
            content_paths.push(a.clone());
            i += 1;
            continue;
        }
        // Clang runs itself as -cc1 and lists resource headers in the depfile.
        // GCC finds cc1 and as relative to its own spelling, and only the
        // driver binary is in the key.
        if a == "-no-canonical-prefixes" {
            if !is_clang_driver(compiler) {
                return Err(unsupported(a));
            }
            canonical_args.push(a.clone());
            preprocess_args.push(a.clone());
            i += 1;
            continue;
        }
        if a == "-mllvm" {
            let next = value(i)?;
            if !mllvm_option(next) {
                return Err(unsupported(&format!("-mllvm {next}")));
            }
            canonical_args.extend([a.clone(), next.clone()]);
            preprocess_args.extend([a.clone(), next.clone()]);
            i += 2;
            continue;
        }
        if a == "-c" {
            has_c = true;
            i += 1;
            continue;
        }
        if (output_file.is_some() && a.starts_with("-o"))
            || (dep_file.is_some() && a.starts_with("-MF"))
        {
            return Err("repeated -o or -MF".into());
        }
        if a == "-o" {
            let next = value(i)?;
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
            let next = value(i)?;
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
            let next = value(i)?;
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
            if has_md {
                return Err("repeated -MD or -MMD".into());
            }
            has_md = true;
            dep_flags.push(a.clone());
            i += 1;
            continue;
        }
        if a == "-MP" {
            dep_flags.push(a.clone());
            i += 1;
            continue;
        }

        if a.starts_with("-M") {
            return Err(unsupported(a)); // Unsupported dependency output mode.
        }
        // -Xclang passes the next argument to the compiler front end, which can
        // load plugins or write other files. Accept only known front-end options,
        // and name any other argument in the reason.
        if a == "-Xclang" {
            let next = value(i)?;
            if !xclang_option(next) {
                return Err(unsupported(&format!("-Xclang {next}")));
            }
            canonical_args.extend([a.clone(), next.clone()]);
            preprocess_args.extend([a.clone(), next.clone()]);
            i += 2;
            continue;
        }
        if let Some(lang) = a.strip_prefix("-x").filter(|lang| !lang.is_empty()) {
            if !supported_language(lang) {
                return Err(unsupported(a));
            }
            canonical_args.push(a.clone());
            preprocess_args.push(a.clone());
            i += 1;
            continue;
        }
        if flag_takes_separate_arg(a) {
            let next = value(i)?;
            if a == "-x" && !supported_language(next) {
                return Err(unsupported(&format!("-x {next}")));
            }
            canonical_args.push(a.clone());
            canonical_args.push(next.clone());
            preprocess_args.push(a.clone());
            preprocess_args.push(next.clone());
            i += 2;
            continue;
        }

        // A language switch such as -x only affects subsequent inputs.
        // Keep the source in place in both the compiler key and the -E command.
        if !a.starts_with('-') {
            if input_file.replace(PathBuf::from(a)).is_some() { return Err("more than one input file".into()); }
        } else if let Some(("-fdebug-compilation-dir" | "-ffile-compilation-dir", dir)) = a.split_once('=') {
            explicit_compilation_dir = !dir.is_empty();
        } else if !object_only_flag(a) {
            return Err(unsupported(a));
        }
        canonical_args.push(a.clone());
        preprocess_args.push(a.clone());
        i += 1;
    }

    if !has_c { return Err("no -c".into()); }
    let input_file = input_file.ok_or("no input file")?;
    if !is_c_cpp_source(&input_file) {
        let ext = input_file.extension().map(|e| e.to_string_lossy()).unwrap_or_default();
        return Err(format!("input is not a C/C++ source (.{ext})"));
    }
    if !resolve_under(cwd, &input_file).is_file() {
        return Err("input file not found".into());
    }
    let (Some(output_file), Some(output_spelling)) = (output_file, output_spelling) else {
        return Err("no -o".into());
    };
    if !has_md && (dep_file.is_some() || !dep_flags.is_empty() || !dep_target_flags.is_empty()) {
        return Err("dependency flags without -MD or -MMD".into());
    }
    if output_file == Path::new("-") || dep_file.as_deref() == Some(Path::new("-")) {
        return Err("output to stdout".into());
    }
    if dep_file.is_none() && has_md {
        let mut d = output_file.clone();
        d.set_extension("d");
        dep_file = Some(d);
    }
    if dep_file.as_ref().is_some_and(|p| resolve_under(cwd, p) == resolve_under(cwd, &output_file)) {
        return Err("depfile is the object file".into());
    }

    Ok(ParsedCompile {
        recorded_args: records_command_line(&args).then(|| args.into_owned()),
        response_files,
        input_file,
        output_file,
        output_spelling,
        dep_file,
        dep_flags,
        dep_target_flags,
        explicit_compilation_dir,
        content_paths,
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

fn has_include_probe(bytes: &[u8], frameworks: bool) -> bool {
    std::str::from_utf8(bytes).map_or(true, |s| s.contains("__has_include") || (frameworks && clang::hidden_probe(s)))
}

fn run_preprocessor(
    compiler: &str, parsed: &ParsedCompile, ctx: &ActionExecCtx, trace: bool,
) -> Option<PreprocessResult> {
    // Preserve the caller's exact -MMD output, but always use the full list
    // (including system headers) to identify a compilation.
    let filtered = parsed.dep_flags.iter().any(|f| f == "-MMD");
    let mode = if filtered { "-MMD" } else { "-MD" };
    let (out, depfile) = preprocess(compiler, parsed, ctx, mode, trace)?;
    let dependencies = if filtered {
        parse_makefile_deps(&preprocess(compiler, parsed, ctx, "-M", false)?.1)
    } else {
        parse_makefile_deps(&depfile)
    };
    Some(PreprocessResult { stdout: out.stdout, stderr: out.stderr, depfile, dependencies })
}

fn preprocess(
    compiler: &str, parsed: &ParsedCompile, ctx: &ActionExecCtx, mode: &str, trace: bool,
) -> Option<(std::process::Output, String)> {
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
    if trace {
        cmd.args(clang::TRACE_FLAGS);
    }
    cmd.args(&parsed.preprocess_args);

    let dest = resolve_under(&ctx.cwd, parsed.dep_file.as_ref().unwrap_or(&parsed.output_file));
    let parent = dest.parent()?;
    fs::create_dir_all(parent).ok()?;
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let path = parent.join(format!(".layr-cc-dep.{}.{seq}.tmp", std::process::id()));
    fs::File::create_new(&path).ok()?;
    let tmp = TempFileGuard(path);
    cmd.arg(mode).arg("-MF").arg(&tmp.0);
    if parsed.dep_flags.iter().any(|f| f == "-MP") {
        cmd.arg("-MP");
    }
    if parsed.dep_target_flags.is_empty() {
        cmd.arg("-MQ").arg(&parsed.output_spelling);
    } else {
        cmd.args(&parsed.dep_target_flags);
    }
    let out = cmd.output().ok()?;
    if !out.status.success() {
        return None;
    }
    let depfile = fs::read_to_string(&tmp.0).ok()?;
    if depfile.is_empty() {
        return None;
    }
    Some((out, depfile))
}

fn compile_key(
    domain: &[u8], version: &str, parsed: &ParsedCompile, ctx: &ActionExecCtx, include_cwd: bool,
) -> blake3::Hasher {
    let mut hasher = blake3::Hasher::new();
    hasher.update(domain);
    hasher.update(version.as_bytes());
    if include_cwd {
        hasher.update(b"\0cwd=");
        hasher.update(ctx.cwd.as_os_str().as_encoded_bytes());
    }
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

    // Output and dependency flags normally do not affect the object.
    // Once embedded, the complete argument sequence is part of its contents.
    if let Some(recorded) = &parsed.recorded_args {
        hasher.update(b"\0recorded\0");
        for arg in recorded {
            hasher.update(arg.as_bytes());
            hasher.update(b"\0");
        }
    }
    for arg in &parsed.canonical_args {
        hasher.update(arg.as_bytes());
        hasher.update(b"\0");
    }
    hasher
}

fn compute_action_key(
    version: &str, parsed: &ParsedCompile, pp: &PreprocessResult, source_hash: &blake3::Hash, ctx: &ActionExecCtx,
) -> Option<String> {
    let mut hasher = compile_key(b"layr-cc-v4\0", version, parsed, ctx, !parsed.explicit_compilation_dir);
    hasher.update(&(pp.stdout.len() as u64).to_le_bytes());
    hasher.update(&pp.stdout);

    // -E can discard columns used by debug info and __builtin_COLUMN().
    // Include bytes from every input, even when the token stream is identical.
    let input = resolve_under(&ctx.cwd, &parsed.input_file);
    let mut found = false;
    for dep in &pp.dependencies {
        let path = resolve_under(&ctx.cwd, Path::new(dep));
        if path == input {
            found = true;
            hasher.update(source_hash.as_bytes());
        } else {
            hasher.update(hash_file_blake3_cached(&path).ok()?.as_bytes());
        }
    }
    found.then(|| format!("cc:{}", hex::encode(hasher.finalize().as_bytes())))
}

fn compute_direct_key(
    version: &str,
    parsed: &ParsedCompile,
    source_hash: &blake3::Hash,
    ctx: &ActionExecCtx,
) -> String {
    // A manifest names absolute headers, even with remapped debug paths.
    // Older framework manifests lack the negative lookups. Keep unrelated hits warm.
    let domain = if clang::frameworks(&parsed.canonical_args) {
        b"layr-cc-direct-v7\0"
    } else {
        b"layr-cc-direct-v6\0"
    };
    let mut hasher = compile_key(domain, version, parsed, ctx, true);
    // Direct hits replay the exact depfile. Object reuse across other target names
    // remains possible through the preprocessed key.
    hasher.update(b"\0deps\0");
    for flag in parsed.dep_flags.iter().chain(&parsed.dep_target_flags) {
        hasher.update(flag.as_bytes());
        hasher.update(b"\0");
    }
    if parsed.dep_file.is_some() && parsed.dep_target_flags.is_empty() {
        hasher.update(parsed.output_spelling.as_bytes());
        hasher.update(b"\0");
    }
    // Empty for every command that was cacheable before, so those keys stay the same.
    if !parsed.content_paths.is_empty() {
        hasher.update(b"\0content-paths\0");
        for flag in &parsed.content_paths {
            hasher.update(flag.as_bytes());
            hasher.update(b"\0");
        }
    }
    hasher.update(source_hash.as_bytes());
    format!("dm:{}", hex::encode(hasher.finalize().as_bytes()))
}

fn extract_include_search_dirs(input_file: &Path, canonical_args: &[String], cwd: &Path) -> Vec<PathBuf> {
    let mut dirs = vec![resolve_under(cwd, input_file.parent().unwrap_or(Path::new("")))];
    let mut args = canonical_args.iter();
    while let Some(arg) = args.next() {
        let Some(rest) = ["-I", "-isystem", "-iquote", "-idirafter"]
            .iter().find_map(|prefix| arg.strip_prefix(prefix)) else {
            if flag_takes_separate_arg(arg) || arg == "-mllvm" {
                args.next();
            }
            continue;
        };
        let dir = if rest.is_empty() { args.next().map(String::as_str).unwrap_or("") } else { rest };
        if !dir.is_empty() && dir != "-" {
            // Preserve symlink spellings so a search directory can be retargeted.
            let path = resolve_under(cwd, Path::new(dir));
            if !dirs.contains(&path) {
                dirs.push(path);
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
            if i == 1 && bytes[0].is_ascii_alphabetic() && matches!(bytes.get(2), Some(b'/' | b'\\')) {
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

fn store_direct_manifest(pool: &ObjectPool, db: &ProjectDb, prepared: &PreparedCompileMiss) -> Result<()> {
    let Some(dep_paths) = &prepared.dep_paths else { return Ok(()) };
    let cwd = &prepared.cwd;
    let abs_input = resolve_under(cwd, &prepared.input_file);
    let search_dirs = if let Some(search) = &prepared.framework_search {
        if !search.unchanged() {
            return Ok(());
        }
        Vec::new()
    } else {
        extract_include_search_dirs(&prepared.input_file, &prepared.canonical_args, cwd)
    };

    let mut headers = Vec::new();
    let mut shadow_set = std::collections::BTreeSet::new();

    for dep in dep_paths {
        let abs = resolve_under(cwd, Path::new(dep));
        if abs == abs_input {
            continue;
        }
        let bytes = fs::read(&abs)?;
        if has_include_probe(&bytes, prepared.framework_search.is_some()) || contains_time_macro(&bytes) {
            return Ok(());
        }
        let digest = blake3::hash(&bytes).to_hex().to_string();

        // The compiler groups -I, -isystem, etc. independently of argv order.
        // For each possible include spelling, check every alternative directory.
        let mut probe = |relative: &Path| {
            for dir in &search_dirs {
                let candidate = dir.join(relative);
                if candidate != abs {
                    shadow_set.insert(candidate.to_string_lossy().to_string());
                }
            }
        };
        let mut matched = false;
        for dir in &search_dirs {
            if let Ok(relative) = abs.strip_prefix(dir) {
                matched = true;
                probe(relative);
            }
        }
        if !matched {
            if let Some(name) = abs.file_name() {
                probe(Path::new(name));
            }
        }
        // Re-open the compiler's spelling on hits so a retargeted symlink invalidates.
        headers.push((abs.to_string_lossy().to_string(), digest));
    }

    let manifest = DirectManifest {
        action_key: prepared.action_key.clone(),
        headers,
        shadow_probes: shadow_set.into_iter().collect(),
        framework_search: prepared.framework_search.clone(),
        depfile: prepared.depfile.clone(),
    };
    let bytes = serde_json::to_vec(&manifest)?;
    let oid = pool.put_blob(&bytes)?;
    upsert_action_row(db, &prepared.direct_key, &oid, bytes.len() as i64)?;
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

    // 1. A competing header may now take precedence (`#461` Case 3a).
    if clang::frameworks(&parsed.canonical_args)
        && !manifest.framework_search.as_deref().is_some_and(clang::Search::unchanged)
    {
        return Ok(None);
    }
    for probe in &manifest.shadow_probes {
        if !matches!(Path::new(probe).try_exists(), Ok(false)) {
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
    let restore = |obj_bytes: &[u8]| -> Result<()> {
        if let Some(dest) = &parsed.dep_file {
            let text = manifest.depfile.as_ref().context("missing direct depfile")?;
            write_output_file_atomic(&resolve_under(&ctx.cwd, dest), text.as_bytes())?;
        }
        write_output_file_atomic(&resolve_under(&ctx.cwd, &parsed.output_file), obj_bytes)
    };
    if let Some(oid) = lookup_action_oid(db, &key)? {
        if let Ok(raw) = pool.get_blob(&oid) {
            if let Ok(obj_bytes) = decode_artifact(&raw) {
                restore(&obj_bytes)?;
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
                            restore(&obj_bytes)?;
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
/// Uses a two-tier memo on Unix: process-local memory cache (shared across requests in the daemon)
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
    let mut file = fs::File::open(&canon).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() {
        return None;
    }
    let stat_key = file_stat_key(&meta);
    let now = now_unix();
    let safe_to_cache = crate::digest_cache::stat_is_outside_racy_window(&stat_key, now)
        && crate::digest_cache::dev_has_trusted_ctime(stat_key.dev, &file);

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

    use std::io::Read as _;
    let mut hasher = blake3::Hasher::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let digest = hasher.finalize().to_hex().to_string();
    let stable_after = safe_to_cache
        && file
            .metadata()
            .ok()
            .is_some_and(|m2| file_stat_key(&m2) == stat_key);
    if stable_after {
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

// Compiler version probing & live preprocessor execution
// (File BLAKE3 stat-cached hashing lives in `crate::digest_cache` so both
// `layr-cc` and `layr-rustc` share identical ctime + FUSE-safe soundness rules.)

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
    let path = if Path::new(compiler).components().count() > 1 {
        resolve_under(cwd, Path::new(compiler))
    } else {
        crate::adapters::executable_path(compiler, env.get("PATH")?, cwd)?
    };
    let resolved = fs::canonicalize(path).ok()?;
    let meta = fs::metadata(&resolved).ok()?;
    let len = meta.len();
    let (mtime_secs, mtime_nanos) = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| (d.as_secs(), d.subsec_nanos()))
        .unwrap_or((0, 0));
    let is_native = is_native_executable_binary(&resolved);

    let cache_path = db.path().with_file_name(COMPILER_DIGESTS_FILE_NAME);
    let path_key = format!("{compiler}\0{}", resolved.display());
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

fn write_output_file_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    crate::cache_common::write_output_file_atomic(path, bytes, "layr-cc", false)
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
enum CounterKind<'a> {
    Hit,
    DirectHit,
    RemoteHit,
    DirectRemoteHit,
    RemoteError,
    Miss,
    Passthrough(&'a str),
}

fn read_counters(db: &ProjectDb) -> PersistedCounters {
    read_json_counters(db, STATS_FILE_NAME)
}

fn write_counters(db: &ProjectDb, c: &PersistedCounters) -> Result<()> {
    write_json_counters(db, STATS_FILE_NAME, c)
}

fn bump_counter(db: &ProjectDb, kind: CounterKind<'_>) -> Result<()> {
    match kind {
        CounterKind::Hit | CounterKind::DirectHit | CounterKind::RemoteHit | CounterKind::DirectRemoteHit => {
            layr_objects::cost::inc(layr_objects::cost::Cost::ActionHits);
        }
        CounterKind::Miss => layr_objects::cost::inc(layr_objects::cost::Cost::ActionMisses),
        CounterKind::Passthrough(_) => {
            layr_objects::cost::inc(layr_objects::cost::Cost::ActionPassthroughs);
        }
        CounterKind::RemoteError => {}
    }
    update_json_counters(db, STATS_FILE_NAME, |c: &mut PersistedCounters| match kind {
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
        CounterKind::Passthrough(reason) => {
            c.passthroughs += 1;
            let reasons = &mut c.passthrough_reasons;
            let key = if reasons.contains_key(reason) || reasons.len() < MAX_PASSTHROUGH_REASONS {
                reason
            } else {
                OTHER_PASSTHROUGH_REASON
            };
            *reasons.entry(key.to_string()).or_default() += 1;
        }
    })
}

#[cfg(all(test, unix))]
mod flag_tests;
