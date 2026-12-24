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

mod clang;
pub mod seed;
use crate::cache_common::{
    for_each_makefile_prereq, is_native_executable_binary, lookup_action_oid, read_json_file,
    resolve_under, run_passthrough, touch_action_keys,
    upsert_action_row, write_json_file, write_output_file_atomic, ResponseFiles,
};
use crate::digest_cache::{hash_file_blake3, hash_file_blake3_cached};
use layr_objects::fsutil::FileStatKey;
use anyhow::{anyhow, bail, Context, Result};
use layr_core::{now_unix, ProjectDb};
use layr_objects::{ObjectId, ObjectPool};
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

/// Attempted RPC failure summary returned alongside a remote action-cache call.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RemoteActionErrors {
    pub count: u64,
    pub last_error: Option<String>,
}

/// Outcome of a remote peer action-cache lookup, including any peer RPC failures
/// observed before a later peer hit or all peers finished.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RemoteActionGet {
    pub hit: Option<(ObjectId, Vec<u8>)>,
    pub errors: RemoteActionErrors,
}

/// Optional remote backend for `layr-cc` action cache read-through / write-through over Layr peers.
///
/// Implementations must be fail-open: attempted RPC failures are counted in `RemoteActionErrors`
/// (peers skipped during offline backoff are not counted) and emit a visible degraded-mode
/// diagnostic so compiler invocations never fail while still surfacing peer degradation loudly.
pub trait ActionCacheRemote: Send + Sync {
    /// Look up `key` on configured peer remote(s), returning any hit plus attempted RPC failures.
    fn get_action(&self, key: &str) -> RemoteActionGet;

    /// Publish `(object_id, artifact_payload)` for `key` to writable peer remote(s),
    /// returning any attempted RPC failures (backed-off peers are skipped).
    fn put_action(&self, key: &str, object_id: &ObjectId, payload: &[u8]) -> RemoteActionErrors;
}

/// Maximum byte length persisted or printed for `last_remote_error`.
pub const MAX_REMOTE_ERROR_BYTES: usize = 200;

/// Single-line, UTF-8 safe diagnostic capped to `max_bytes`.
pub fn truncate_diagnostic(text: &str, max_bytes: usize) -> String {
    let line = text.lines().next().unwrap_or("").trim();
    if line.len() <= max_bytes { return line.to_string(); }
    let budget = max_bytes.saturating_sub(3);
    let end = (0..=budget.min(line.len())).rev().find(|&i| line.is_char_boundary(i)).unwrap_or(0);
    format!("{}...", &line[..end])
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
struct PersistedCounters {
    hits: u64,
    #[serde(default)] direct_hits: u64,
    #[serde(default)] remote_hits: u64,
    #[serde(default)] remote_errors: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")] last_remote_error: Option<String>,
    misses: u64,
    passthroughs: u64,
    /// Passthrough count per reason, such as `unsupported flag -fexample`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")] passthrough_reasons: BTreeMap<String, u64>,
}

/// Distinct passthrough reasons kept in the stats file. Later reasons count as `other`.
const MAX_PASSTHROUGH_REASONS: usize = 100;
const OTHER_PASSTHROUGH_REASON: &str = "other";
/// Set to `1` to print `layr-cc: passthrough: <reason>` on stderr for each uncached command.
pub const EXPLAIN_ENV: &str = "LAYR_CC_EXPLAIN";

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ActionCacheStats {
    pub hits: u64,
    #[serde(default)] pub direct_hits: u64,
    #[serde(default)] pub remote_hits: u64,
    #[serde(default)] pub remote_errors: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub last_remote_error: Option<String>,
    pub misses: u64,
    pub passthroughs: u64,
    #[serde(default)] pub passthrough_reasons: BTreeMap<String, u64>,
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
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    plugin_inputs: Vec<(String, Vec<(usize, String)>)>,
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

/// Optional C/C++ compiler action cache backed by `ObjectPool` + `meta.sqlite` `action_cache`.
pub struct ActionCache;

impl ActionCache {
    /// Multicall entry point: execute a compiler command with transparent C/C++ `.o` caching.
    /// Returns the process exit code (0 on cache hit or successful compile).
    #[cfg(test)]
    pub(crate) fn exec_compiler(pool: &ObjectPool, db: &ProjectDb, args: &[String]) -> i32 {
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
            Err(_) if args.is_empty() => 1,
            Err(_) => run_passthrough(&args[0], &args[1..]).unwrap_or(1),
        }
    }

    /// Detailed variant returning whether the command was a `Hit`, `Miss`, or `Passthrough`.
    #[cfg(test)]
    pub(crate) fn exec_compiler_detailed(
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
        let direct = !ctx.disable_direct && parsed.direct_allowed && parsed.response_files.is_empty()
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
        let plugin_inputs = parsed.plugin_args.into_iter()
            .filter(|(flag, val, _)| flag != "-add-plugin" && !val.is_empty())
            .map(|(_, val, files)| (val, files))
            .collect();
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
            plugin_inputs,
        };
        let restore = |obj_bytes: &[u8]| -> Result<()> {
            restore_cc_outputs(
                &ctx.cwd,
                parsed.dep_file.as_deref(),
                prepared.depfile.as_deref(),
                &prepared.output_file,
                obj_bytes,
            )?;
            let _ = store_direct_manifest(pool, db, &prepared);
            Ok(())
        };

        if let Some(object_id) = lookup_or_fetch_artifact(pool, db, remote, &key, None, &restore)? {
            return Ok(ActionLookupOutcome::Hit { key, object_id });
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
        if !prepared.response_files.unchanged()
            || !prepared.plugin_inputs.iter().all(|(val, expected)| {
                observe_plugin_value(db, &prepared.cwd, "", val).ok().as_ref() == Some(expected)
            })
        {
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

    /// Record attempted remote RPC failures and their most recent concise reason.
    pub fn record_remote_errors(db: &ProjectDb, errors: &RemoteActionErrors) {
        if errors.count > 0 {
            let _ = bump_counter(db, CounterKind::RemoteError(errors.count, errors.last_error.as_deref()));
        }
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
                    return Ok(ActionExecOutcome::Miss { key: prepared.action_key, object_id: ObjectId::ZERO, exit_code });
                }
                let Ok(Some((key, object_id, payload))) = Self::store_prepared(pool, db, &prepared) else {
                    return Ok(ActionExecOutcome::Miss { key: prepared.action_key, object_id: ObjectId::ZERO, exit_code });
                };
                if let Some(rem) = remote {
                    Self::record_remote_errors(db, &rem.put_action(&key, &object_id, &payload));
                }
                Ok(ActionExecOutcome::Miss { key, object_id, exit_code })
            }
        }
    }

    /// Read compiler action cache hit/miss/passthrough counters and stored entry totals.
    pub fn stats(db: &ProjectDb) -> Result<ActionCacheStats> {
        let counters: PersistedCounters = read_json_file(&db.path().with_file_name(STATS_FILE_NAME));
        let (stored_entries, stored_bytes) = db.read(|conn| {
            Ok(conn.query_row(
                "SELECT COUNT(*), COALESCE(SUM(bytes), 0) FROM action_cache WHERE key LIKE 'cc:%'",
                [],
                |r| Ok((r.get::<_, i64>(0)?.max(0) as usize, r.get::<_, i64>(1)?.max(0) as u64)),
            )?)
        })?;
        Ok(ActionCacheStats {
            hits: counters.hits,
            direct_hits: counters.direct_hits,
            remote_hits: counters.remote_hits,
            remote_errors: counters.remote_errors,
            last_remote_error: counters.last_remote_error.as_deref().map(|s| truncate_diagnostic(s, MAX_REMOTE_ERROR_BYTES)),
            misses: counters.misses,
            passthroughs: counters.passthroughs,
            passthrough_reasons: counters.passthrough_reasons,
            stored_entries,
            stored_bytes,
        })
    }

    /// Reset hit/miss/passthrough counters to zero.
    #[cfg(test)]
    pub fn zero_stats(db: &ProjectDb) -> Result<()> {
        update_counters(db, |c| *c = PersistedCounters::default())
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
    is_clang: bool,
    has_sys_header_deps: bool,
    direct_allowed: bool,
    /// Original spellings of content-keyed file flags. The compiler names these
    /// files in the depfile, so a direct hit must match them too.
    content_paths: Vec<String>,
    /// Key-only `-Xclang` plugin entries `(flag, raw_value, [(byte_offset, blake3_hex)])`.
    /// Kept out of `canonical_args` so plugin payloads are never parsed as driver options.
    plugin_args: Vec<(String, String, Vec<(usize, String)>)>,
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
    let base = Path::new(compiler).file_name().and_then(|s| s.to_str()).unwrap_or("").to_ascii_lowercase();
    let base = base.strip_suffix(".exe").unwrap_or(&base);
    matches!(base, "clang" | "clang++" | "cc" | "c++" | "gcc" | "g++")
        || ["clang-", "clang++-", "gcc-", "g++-"].iter().any(|p| base.starts_with(p))
}

fn is_clang_driver(compiler: &str) -> bool {
    Path::new(compiler).file_name().and_then(|s| s.to_str()).is_some_and(|base| base.starts_with("clang"))
}

fn is_c_cpp_source(path: &Path) -> bool {
    path.extension().and_then(|e| e.to_str())
        .is_some_and(|ext| matches!(ext, "c" | "cc" | "cpp" | "cxx" | "C" | "m" | "mm" | "i" | "ii"))
}

fn flag_takes_separate_arg(flag: &str) -> bool {
    matches!(flag,
        "-I" | "-isystem" | "-iquote" | "-idirafter" | "-include" | "-imacros"
        | "-D" | "-U" | "-x" | "-target" | "-arch" | "-isysroot" | "-iframework"
        | "-F" | "-L" | "-l" | "-B" | "--sysroot"
    )
}

// Positive/negative `-f<X>` / `-fno-<X>` codegen and diagnostic toggles.
// The last flag wins in the compiler, so the key keeps every flag in command order.
const TOGGLE_F_FLAGS: &[&str] = &[
    "PIC", "pic", "PIE", "pie", "exceptions", "rtti", "function-sections", "data-sections",
    "unique-section-names", "addrsig", "omit-frame-pointer", "visibility-inlines-hidden",
    "strict-aliasing", "common", "color-diagnostics", "math-errno", "signed-zeros",
    "unwind-tables", "asynchronous-unwind-tables", "record-command-line", "record-gcc-switches",
    "delete-null-pointer-checks", "strict-overflow", "ident", "stack-protector",
    "merge-all-constants", "lifetime-dse", "complete-member-pointers",
    "diagnostics-show-inlining-chain", "tree-vectorize", "vectorize", "slp-vectorize",
    "objc-weak", "blocks", "objc-arc", "objc-arc-exceptions",
    "module-local-hints", "sized-deallocation", "align-functions", "objc-exceptions",
    "short-enums", "parse-all-comments", "experimental-relative-c++-abi-vtables",
];

// A hit can reproduce one object and its optional dependency file. Keep the
// supported flag set explicit: new compiler modes can write other files or
// skip writing the object altogether (e.g. split DWARF or syntax checks).
fn object_only_flag(arg: &str) -> bool {
    matches!(arg,
        "-g" | "-g0" | "-g1" | "-g2" | "-g3" | "-gline-tables-only" | "-ggdb"
        | "-grecord-command-line" | "-gno-record-command-line" | "-grecord-gcc-switches" | "-gno-record-gcc-switches"
        | "-gsimple-template-names" | "-gno-simple-template-names"
        | "-gsimple-template-names=simple" | "-gsimple-template-names=mangled"
        | "-O" | "-O0" | "-O1" | "-O2" | "-O3" | "-Os" | "-Oz" | "-Og" | "-Ofast"
        | "-fstack-protector-strong" | "-fstack-protector-all" | "-moutline" | "-mno-outline"
        | "-mmark-bti-property"
        | "-pthread" | "-pipe" | "-pedantic" | "-pedantic-errors" | "-w"
        | "-nostdinc" | "-nostdinc++" | "-m32" | "-m64"
        | "-Wall" | "-Wextra" | "-Wpedantic" | "-Werror"
    )
        || arg.strip_prefix("-fno-").or_else(|| arg.strip_prefix("-f"))
            .is_some_and(|name| TOGGLE_F_FLAGS.contains(&name))
        || ["-D", "-U", "-I", "-F", "-iframework", "-isystem", "-iquote", "-idirafter", "-std=", "-stdlib=",
            "--target=", "--sysroot=", "-fvisibility=",
            "-fdebug-prefix-map=", "-ffile-prefix-map=", "-fmacro-prefix-map=", "-gdwarf-"]
            .iter().any(|prefix| arg.starts_with(prefix))
        || x86_isa_flag(arg)
        || warning_flag(arg)
        || object_only_value_flag(arg)
}

// Explicit deterministic x86 SIMD/ISA toggles (positive `-m<feat>` and negative `-mno-<feat>`).
// Every flag is kept in both the cache key and the `-E` command so target macros (`__AVX2__`,
// `__SSE4_1__`, etc.) match the compiled object.
const X86_ISA_FEATURES: &[&str] = &[
    "mmx", "sse", "sse2", "sse3", "ssse3", "sse4.1", "sse4.2",
    "avx", "avx2", "fma", "f16c", "bmi", "bmi2", "popcnt", "aes", "pclmul", "sha",
    "avx512f", "avx512bw", "avx512cd", "avx512dq", "avx512vl", "avx512vnni", "avx512vbmi",
    "avx512fp16", "avx512bf16", "avxvnni", "avxvnniint8", "gfni", "amx-int8", "amx-tile", "amx-fp16",
];

fn x86_isa_flag(arg: &str) -> bool {
    arg.strip_prefix("-mno-")
        .or_else(|| arg.strip_prefix("-m"))
        .is_some_and(|feat| X86_ISA_FEATURES.contains(&feat))
}

// Deterministic integrated-assembler flags that only alter relocation encoding or debug compilation dir.
fn assembler_flag(arg: &str) -> Option<bool> {
    let rest = arg.strip_prefix("-Wa,")?;
    if rest.is_empty() { return None; }
    let mut iter = rest.split(',');
    let mut has_comp_dir = false;
    while let Some(opt) = iter.next() {
        match opt {
            "--crel" | "--no-crel" | "--allow-experimental-crel" => {}
            "-fdebug-compilation-dir" => {
                if iter.next().is_none_or(str::is_empty) { return None; }
                has_comp_dir = true;
            }
            _ => return None,
        }
    }
    Some(has_comp_dir)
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
        "-mmacos-version-min" | "-mmacosx-version-min"
        | "-miphoneos-version-min" | "-mios-version-min" | "-mios-simulator-version-min" => {
            !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit() || b == b'.')
        }
        "-mtargetos" => !value.is_empty() && value.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_')),
        "-fsanitize" | "-fsanitize-trap" | "-fsanitize-ignore-for-ubsan-feature" => {
            value.split(',').all(|check| check == "alloc-token" || UBSAN_CHECKS.contains(&check))
        }
        "-fno-sanitize" => {
            value.split(',').all(|check| matches!(check, "alloc-token" | "function") || UBSAN_CHECKS.contains(&check))
        }
        "-fvisibility-global-new-delete" => matches!(value, "default" | "protected" | "hidden" | "force-hidden"),
        "-ferror-limit" => !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()),
        "-mbranch-protection" => {
            matches!(value, "none" | "standard")
                || (!value.is_empty() && value.split('+').all(|t| matches!(t, "bti" | "pac-ret" | "leaf" | "b-key" | "pc" | "gcs")))
        }
        "-mprefer-vector-width" => value == "none" || (!value.is_empty() && value.bytes().all(|b| b.is_ascii_digit())),
        "-mcmodel" => matches!(value, "tiny" | "small" | "kernel" | "medium" | "large"),
        "--system-header-prefix" | "--no-system-header-prefix" => !value.is_empty(),
        // Explicit CPU targets are deterministic; `native` (and `native+...`) depends on host CPU.
        "-march" | "-mcpu" | "-mtune" => {
            let base = value.split('+').next().unwrap_or("");
            !base.is_empty() && !base.eq_ignore_ascii_case("native")
        }
        // Names the module that the source belongs to. Without -fmodules or a
        // module map flag (neither is accepted), Clang reads no module maps.
        "-fmodule-name" => !value.is_empty(),
        // Used only when the compiler crashes, and a failed compile is never stored.
        "-fcrash-diagnostics-dir" => !value.is_empty(),
        _ => false,
    }
}

// `-mllvm` takes one LLVM option as the next argument. Accept only options that
// tune code generation. Others can write files or print pass output.
fn mllvm_option(value: &str) -> bool {
    if let Some(v) = value.strip_prefix("-enable-ext-tsp-block-placement=") {
        return matches!(v, "0" | "1" | "true" | "false");
    }
    if let Some(v) = value.strip_prefix("-machine-outliner-reruns=") {
        return !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit());
    }
    [
        "-instcombine-lower-dbg-declare=",
        "-split-threshold-for-reg-with-hint=",
    ]
    .iter()
    .any(|prefix| {
        value.strip_prefix(prefix).is_some_and(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_alphanumeric()))
    })
}

// Front-end options accepted after -Xclang (or -Xclang=<val>). -sys-header-deps adds system
// headers to the -MMD depfile and does not change the object. Built-in plugins
// declared read-only in `[action_cache] clang_plugins` in `layr.toml` are
// accepted without `-load`; any plugin argument naming a regular file is
// content-hashed into the key.
fn xclang_option(value: &str) -> bool {
    matches!(value, "-sys-header-deps" | "-fno-cxx-modules" | "-fno-lifetime-safety-inference")
        || value
            .strip_prefix("-falloc-token-mode=")
            .is_some_and(|m| !m.is_empty() && m.bytes().all(|b| b.is_ascii_alphanumeric()))
}

fn xclang_target_feature(value: &str) -> bool {
    value.strip_prefix(['+', '-']).is_some_and(|feat| {
        !feat.is_empty() && feat.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
    })
}

fn xclang_next(args: &[String], i: usize) -> Option<(&str, usize)> {
    let cur = args.get(i)?.as_str();
    if cur == "-Xclang" {
        args.get(i + 1).map(|v| (v.as_str(), 2))
    } else {
        cur.strip_prefix("-Xclang=").filter(|v| !v.is_empty()).map(|v| (v, 1))
    }
}

fn plugin_path_candidates(val: &str) -> impl Iterator<Item = (usize, &str)> {
    let whole = (!val.is_empty()).then_some((0, val));
    let suffixes = val.match_indices('=').filter_map(|(pos, _)| {
        let start = pos + 1;
        let tail = &val[start..];
        (!tail.is_empty()).then_some((start, tail))
    });
    whole.into_iter().chain(suffixes)
}

fn observe_plugin_value(
    db: &ProjectDb, cwd: &Path, next: &str, val: &str,
) -> Result<Vec<(usize, String)>, String> {
    let mut files = Vec::new();
    for (offset, cand) in plugin_path_candidates(val) {
        let abs = resolve_under(cwd, Path::new(cand));
        match fs::metadata(&abs) {
            Ok(meta) if meta.is_file() => {
                let digest = profile_input_digest(db, &abs)
                    .ok_or_else(|| format!("unreadable file in -Xclang {next}"))?;
                files.push((offset, digest));
            }
            Ok(_) => return Err(format!("non-file path in -Xclang {next}")),
            Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => {}
            Err(_) => return Err(format!("inaccessible path in -Xclang {next}")),
        }
    }
    Ok(files)
}

fn parse_xclang_plugin(
    db: &ProjectDb, compiler: &str, args: &[String], i: usize, next: &str, step1: usize, cwd: &Path,
    plugins: &[String], plugin_args: &mut Vec<(String, String, Vec<(usize, String)>)>,
) -> Result<usize, String> {
    let Some((val, step2)) = is_clang_driver(compiler).then(|| xclang_next(args, i + step1)).flatten() else {
        return Err(unsupported(&format!("-Xclang {next}")));
    };
    if next == "-add-plugin" {
        if val.is_empty() || !plugins.iter().any(|p| p == val) {
            return Err(unsupported(&format!("-Xclang -add-plugin {val}")));
        }
        plugin_args.push((next.into(), val.to_string(), Vec::new()));
        return Ok(step1 + step2);
    }
    let plugin = next.strip_prefix("-plugin-arg-").unwrap_or("");
    if plugin.is_empty() || !plugins.iter().any(|p| p == plugin) {
        return Err(unsupported(&format!("-Xclang {next}")));
    }
    let obs = observe_plugin_value(db, cwd, next, val)?;
    plugin_args.push((next.into(), val.to_string(), obs));
    Ok(step1 + step2)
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
    ["-fprofile-use=", "-fprofile-instr-use=", "-fprofile-sample-use="].into_iter()
        .find_map(|p| flag.strip_prefix(p).filter(|r| !r.is_empty()).map(|r| (p, r)))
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

    let (args, response_files) = ResponseFiles::expand(args, cwd).ok_or("unsupported response file")?;
    let value = |i: usize| args.get(i + 1).ok_or_else(|| format!("flag {} without a value", args[i]));
    let mut has_c = false;
    let mut explicit_compilation_dir = false;
    let mut has_sys_header_deps = false;
    let mut direct_allowed = true;
    let (mut g_record, mut f_record) = (false, false);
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
    let mut plugin_args: Vec<(String, String, Vec<(usize, String)>)> = Vec::new();
    let mut clang_plugins: Option<Vec<String>> = None;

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
        // Clang-only driver flags:
        // - `-no-canonical-prefixes`: Clang runs itself as -cc1 and lists resource headers in the
        //   depfile; GCC finds cc1 and as relative to its own spelling.
        // - `-ObjC` / `-ObjC++`: Clang deterministic language toggles equivalent to
        //   `-x objective-c` / `-x objective-c++`.
        if matches!(a.as_str(), "-no-canonical-prefixes" | "-ObjC" | "-ObjC++") {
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
        if let Some((flag, rest)) = ["-o", "-MF", "-MT", "-MQ"].into_iter().find_map(|f| a.strip_prefix(f).map(|r| (f, r))) {
            let val = if rest.is_empty() { let v = value(i)?; i += 1; v.as_str() } else { rest };
            match flag {
                "-o" => { output_file = Some(PathBuf::from(val)); output_spelling = Some(val.to_string()); }
                "-MF" => dep_file = Some(PathBuf::from(val)),
                _ => dep_target_flags.extend([flag.to_string(), val.to_string()]),
            }
            i += 1;
            continue;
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
        if a == "-Xclang" || a.starts_with("-Xclang=") {
            let (next, step) = if a == "-Xclang" {
                (value(i)?.as_str(), 2usize)
            } else {
                let Some(val) = a.strip_prefix("-Xclang=").filter(|v| !v.is_empty()) else {
                    return Err(unsupported(a));
                };
                (val, 1usize)
            };
            if xclang_option(next) {
                if next == "-sys-header-deps" { has_sys_header_deps = true; }
                canonical_args.extend_from_slice(&args[i..i + step]);
                preprocess_args.extend_from_slice(&args[i..i + step]);
                i += step;
                continue;
            }
            if next == "-target-feature" {
                let Some((feat, step2)) = xclang_next(&args, i + step) else {
                    return Err(unsupported(&format!("-Xclang {next}")));
                };
                if !xclang_target_feature(feat) {
                    return Err(unsupported(&format!("-Xclang {next} -Xclang {feat}")));
                }
                canonical_args.extend_from_slice(&args[i..i + step + step2]);
                preprocess_args.extend_from_slice(&args[i..i + step + step2]);
                i += step + step2;
                continue;
            }
            if next == "-add-plugin" || next.starts_with("-plugin-arg-") {
                let plugins = clang_plugins.get_or_insert_with(|| {
                    db.path().parent()
                        .map(|p| layr_core::RepoConfig::load_action_cache_plugins(p, cwd))
                        .unwrap_or_default()
                });
                i += parse_xclang_plugin(db, compiler, &args, i, next, step, cwd, plugins, &mut plugin_args)?;
                continue;
            }
            return Err(if step == 1 { unsupported(a) } else { unsupported(&format!("-Xclang {next}")) });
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
        } else if a.strip_prefix("--gcc-toolchain=").is_some_and(|v| !v.is_empty()) {
            // Clang selects the highest GCC version under this root dynamically, so
            // direct manifests cannot validate new sibling versions; use -E hits only.
            direct_allowed = false;
        } else if let Some(has_comp_dir) = assembler_flag(a) {
            if has_comp_dir { explicit_compilation_dir = true; }
            canonical_args.push(a.clone());
            i += 1;
            continue;
        } else if !object_only_flag(a) {
            return Err(unsupported(a));
        } else {
            match a.as_str() {
                "-grecord-command-line" | "-grecord-gcc-switches" => g_record = true,
                "-gno-record-command-line" | "-gno-record-gcc-switches" => g_record = false,
                "-frecord-command-line" | "-frecord-gcc-switches" => f_record = true,
                "-fno-record-command-line" | "-fno-record-gcc-switches" => f_record = false,
                _ => {}
            }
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
        recorded_args: (g_record || f_record).then(|| args.into_owned()),
        response_files,
        input_file,
        output_file,
        output_spelling,
        dep_file,
        dep_flags,
        dep_target_flags,
        explicit_compilation_dir,
        is_clang: is_clang_driver(compiler),
        has_sys_header_deps,
        direct_allowed,
        content_paths,
        plugin_args,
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
    // (including system headers) to identify a compilation. When Clang runs
    // with `-Xclang -sys-header-deps`, its `-MMD` output already includes
    // system headers, so a second `-E -M` invocation is unnecessary.
    let filtered = parsed.dep_flags.iter().any(|f| f == "-MMD");
    let mode = if filtered { "-MMD" } else { "-MD" };
    let (out, depfile) = preprocess(compiler, parsed, ctx, mode, trace)?;
    let dependencies = if filtered && !(parsed.is_clang && parsed.has_sys_header_deps) {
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
    // Clang `-c` runs its own `-cc1` and integrated assembler and never searches `PATH`
    // (`-fno-integrated-as` is rejected); compiler binary BLAKE3 + `--version` + SDK/include
    // env vars remain in the key. Non-Clang drivers (e.g. gcc) keep `PATH` in the key.
    for &var in CODEGEN_ENV_VARS {
        if parsed.is_clang && var == "PATH" {
            continue;
        }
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
    if !parsed.plugin_args.is_empty() {
        hasher.update(b"\0plugins-v2\0");
        for (flag, val, files) in &parsed.plugin_args {
            hasher.update(&(flag.len() as u64).to_le_bytes());
            hasher.update(flag.as_bytes());
            hasher.update(&(val.len() as u64).to_le_bytes());
            hasher.update(val.as_bytes());
            hasher.update(&(files.len() as u64).to_le_bytes());
            for (offset, digest) in files {
                let cand = &val[*offset..];
                hasher.update(&(cand.len() as u64).to_le_bytes());
                hasher.update(cand.as_bytes());
                hasher.update(digest.as_bytes());
            }
        }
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
            if flag_takes_separate_arg(arg) || matches!(arg.as_str(), "-mllvm" | "-Xclang") {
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
    let mut deps = Vec::new();
    for_each_makefile_prereq(text, true, true, |tok| { deps.push(tok.to_owned()); false });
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
        restore_cc_outputs(
            &ctx.cwd,
            parsed.dep_file.as_deref(),
            manifest.depfile.as_deref(),
            &parsed.output_file,
            obj_bytes,
        )
    };
    if let Some(object_id) =
        lookup_or_fetch_artifact(pool, db, remote, &key, Some(direct_key), &restore)?
    {
        return Ok(Some(ActionExecOutcome::Hit { key, object_id }));
    }

    Ok(None)
}

fn restore_cc_outputs(
    cwd: &Path,
    dep_file: Option<&Path>,
    dep_text: Option<&str>,
    output_file: &Path,
    obj_bytes: &[u8],
) -> Result<()> {
    if let Some(dest) = dep_file {
        let text = dep_text.context("missing depfile content")?;
        write_output_file_atomic(&resolve_under(cwd, dest), text.as_bytes(), "layr-cc")?;
    }
    write_output_file_atomic(&resolve_under(cwd, output_file), obj_bytes, "layr-cc")
}

fn lookup_or_fetch_artifact(
    pool: &ObjectPool,
    db: &ProjectDb,
    remote: Option<&dyn ActionCacheRemote>,
    key: &str,
    direct_key: Option<&str>,
    restore: &dyn Fn(&[u8]) -> Result<()>,
) -> Result<Option<ObjectId>> {
    let local_counter = if direct_key.is_some() { CounterKind::DirectHit } else { CounterKind::Hit };
    if let Some(oid) = lookup_action_oid(db, key)?
        && let Ok(raw) = pool.get_blob(&oid)
        && let Ok(obj_bytes) = decode_artifact(&raw)
    {
        restore(obj_bytes)?;
        match direct_key {
            Some(dk) => touch_action_keys(db, &[key, dk]),
            None => touch_action_keys(db, &[key]),
        }
        let _ = bump_counter(db, local_counter);
        return Ok(Some(oid));
    }
    let Some(rem) = remote else { return Ok(None) };
    let mut res = rem.get_action(key);
    let Some((oid, raw)) = res.hit else {
        ActionCache::record_remote_errors(db, &res.errors);
        return Ok(None);
    };
    let obj_bytes = match decode_artifact(&raw) {
        Ok(bytes) => bytes,
        Err(_) => {
            res.errors.count += 1;
            res.errors.last_error = Some("corrupt remote artifact".into());
            ActionCache::record_remote_errors(db, &res.errors);
            return Ok(None);
        }
    };
    match pool.put_blob(&raw) {
        Ok(stored) if stored == oid => {}
        Ok(_) => {
            res.errors.count += 1;
            res.errors.last_error = Some("remote artifact object id mismatch".into());
            ActionCache::record_remote_errors(db, &res.errors);
            return Ok(None);
        }
        Err(err) => {
            ActionCache::record_remote_errors(db, &res.errors);
            return Err(err);
        }
    }
    if let Err(err) = restore(obj_bytes).and_then(|()| upsert_action_row(db, key, &oid, raw.len() as i64)) {
        ActionCache::record_remote_errors(db, &res.errors);
        return Err(err);
    }
    let remote_counter = if direct_key.is_some() {
        CounterKind::DirectRemoteHit(&res.errors)
    } else {
        CounterKind::RemoteHit(&res.errors)
    };
    let _ = bump_counter(db, remote_counter);
    Ok(Some(oid))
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
    let now = now_unix();
    let mut file = fs::File::open(&canon).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() {
        return None;
    }
    let stat_key = FileStatKey::of(&meta);
    let safe_to_cache = stat_key.trusted(&file, now);

    let mem = MEM_CACHE.get_or_init(|| std::sync::RwLock::new(std::collections::HashMap::new()));
    if safe_to_cache
        && let Ok(guard) = mem.read()
        && let Some((cached_key, cached_hex)) = guard.get(&canon)
        && *cached_key == stat_key
    {
        return Some(cached_hex.clone());
    }

    let cache_path = db.path().with_file_name(PROFILE_DIGESTS_FILE_NAME);
    let path_key = canon.to_string_lossy().to_string();
    if safe_to_cache {
        let map: BTreeMap<String, CachedProfileDigest> = read_json_file(&cache_path);
        if let Some(entry) = map.get(&path_key)
            && (entry.dev, entry.ino, entry.size, entry.mtime_secs, entry.mtime_nanos, entry.ctime_secs, entry.ctime_nanos)
                == (stat_key.dev, stat_key.ino, stat_key.size, stat_key.mtime_secs, stat_key.mtime_nanos, stat_key.ctime_secs, stat_key.ctime_nanos)
        {
            if let Ok(mut guard) = mem.write() {
                if guard.len() >= 1024 { guard.clear(); }
                guard.insert(canon, (stat_key, entry.blake3.clone()));
            }
            return Some(entry.blake3.clone());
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
            .is_some_and(|m2| FileStatKey::of(&m2) == stat_key);
    if stable_after {
        if let Ok(mut guard) = mem.write() {
            if guard.len() >= 1024 {
                guard.clear();
            }
            guard.insert(canon, (stat_key.clone(), digest.clone()));
        }
        let lock = PROFILE_DIGESTS_LOCK.get_or_init(|| Mutex::new(()));
        if let Ok(_guard) = lock.lock() {
            let mut map: BTreeMap<String, CachedProfileDigest> = read_json_file(&cache_path);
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
            write_json_file(&cache_path, &map, "prof");
        }
    }
    Some(digest)
}

// Compiler version probing & live preprocessor execution
// (File BLAKE3 stat-cached hashing lives in `crate::digest_cache`.)

fn probe_compiler_version_live(
    compiler: &str,
    cwd: &Path,
    env: &BTreeMap<String, String>,
) -> Option<String> {
    let mut cmd = Command::new(compiler);
    cmd.current_dir(cwd).arg("--version");
    for &var in CODEGEN_ENV_VARS {
        if let Some(val) = env.get(var) {
            cmd.env(var, val);
        } else {
            cmd.env_remove(var);
        }
    }
    let out = cmd.output().ok()?;
    if !out.status.success() {
        return None;
    }
    [&out.stdout, &out.stderr]
        .into_iter()
        .map(|bytes| String::from_utf8_lossy(bytes).trim().to_string())
        .find(|text| !text.is_empty())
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
    let mut map: BTreeMap<String, CachedCompilerDigest> = read_json_file(&cache_path);

    if let Some(entry) = map.get(&path_key).cloned()
        && (entry.len, entry.mtime_secs, entry.mtime_nanos) == (len, mtime_secs, mtime_nanos)
    {
        if is_native && let Some(ref cached_ver) = entry.version_output {
            return Some(format!("blake3:{}\n{cached_ver}", entry.blake3));
        }
        let combined = probe_compiler_version_live(compiler, cwd, env)?;
        if is_native {
            let mut updated = entry.clone();
            updated.version_output = Some(combined.clone());
            map.insert(path_key, updated);
            write_json_file(&cache_path, &map, "comp");
        }
        return Some(format!("blake3:{}\n{combined}", entry.blake3));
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
                    version_output: is_native.then(|| combined.clone()),
                },
            );
            write_json_file(&cache_path, &map, "comp");
            format!("blake3:{digest}")
        }
        Err(_) => format!("{}|{}|{}", resolved.display(), len, mtime_secs),
    };
    Some(format!("{identity}\n{combined}"))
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

fn decode_artifact(raw: &[u8]) -> Result<&[u8]> {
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
    Ok(&raw[12..])
}

#[derive(Clone, Copy)]
enum CounterKind<'a> {
    Hit,
    DirectHit,
    RemoteHit(&'a RemoteActionErrors),
    DirectRemoteHit(&'a RemoteActionErrors),
    RemoteError(u64, Option<&'a str>),
    Miss,
    Passthrough(&'a str),
}

fn apply_remote_errors(c: &mut PersistedCounters, count: u64, reason: Option<&str>) {
    if count > 0 {
        c.remote_errors += count;
        if let Some(r) = reason {
            c.last_remote_error = Some(truncate_diagnostic(r, MAX_REMOTE_ERROR_BYTES));
        }
    }
}

fn bump_counter(db: &ProjectDb, kind: CounterKind<'_>) -> Result<()> {
    match kind {
        CounterKind::Hit | CounterKind::DirectHit | CounterKind::RemoteHit(_) | CounterKind::DirectRemoteHit(_) =>
            layr_objects::cost::inc(layr_objects::cost::Cost::ActionHits),
        CounterKind::Miss => layr_objects::cost::inc(layr_objects::cost::Cost::ActionMisses),
        CounterKind::Passthrough(_) => layr_objects::cost::inc(layr_objects::cost::Cost::ActionPassthroughs),
        CounterKind::RemoteError(..) => {}
    }
    update_counters(db, |c| match kind {
        CounterKind::Hit => c.hits += 1,
        CounterKind::DirectHit => { c.hits += 1; c.direct_hits += 1; }
        CounterKind::RemoteHit(e) => { c.hits += 1; c.remote_hits += 1; apply_remote_errors(c, e.count, e.last_error.as_deref()); }
        CounterKind::DirectRemoteHit(e) => { c.hits += 1; c.direct_hits += 1; c.remote_hits += 1; apply_remote_errors(c, e.count, e.last_error.as_deref()); }
        CounterKind::RemoteError(n, reason) => apply_remote_errors(c, n, reason),
        CounterKind::Miss => c.misses += 1,
        CounterKind::Passthrough(reason) => {
            c.passthroughs += 1;
            let key = if c.passthrough_reasons.contains_key(reason) || c.passthrough_reasons.len() < MAX_PASSTHROUGH_REASONS {
                reason
            } else { OTHER_PASSTHROUGH_REASON };
            *c.passthrough_reasons.entry(key.to_string()).or_default() += 1;
        }
    })
}

// Each compiler wrapper is a separate process. Lock a stable sibling because
// the JSON file itself is replaced atomically on every update.
fn update_counters(db: &ProjectDb, mutate: impl FnOnce(&mut PersistedCounters)) -> Result<()> {
    let path = db.path().with_file_name(STATS_FILE_NAME);
    let lock = fs::File::options().create(true).truncate(false).read(true).write(true).open(path.with_extension("lock"))?;
    lock.lock()?;
    let mut counters: PersistedCounters = read_json_file(&path);
    if let Some(err) = &mut counters.last_remote_error
        && (err.len() > MAX_REMOTE_ERROR_BYTES || err.contains('\n'))
    {
        *err = truncate_diagnostic(err, MAX_REMOTE_ERROR_BYTES);
    }
    mutate(&mut counters);
    write_output_file_atomic(&path, &serde_json::to_vec(&counters)?, "stats")
}

#[cfg(all(test, unix))]
mod flag_tests;
