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
mod flags;
mod probes;
pub mod seed;
use crate::cache_common::{
    ResponseFiles, for_each_makefile_prereq, is_native_executable_binary, lookup_action_oid, read_json_file, resolve_under,
    run_passthrough, touch_action_keys, upsert_action_row, write_json_file, write_output_file_atomic,
};
use crate::digest_cache::{hash_file_blake3_cached, hash_open_file_blake3};
use anyhow::{Context, Result, anyhow, bail};
use layr_core::{ProjectDb, now_unix};
use layr_objects::fsutil::FileStatKey;
use layr_objects::{ObjectId, ObjectPool};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock, RwLock};

const ARTIFACT_MAGIC: &[u8; 4] = b"LCC2";
const STATS_FILE_NAME: &str = "action_cache_stats.json";
const COMPILER_DIGESTS_FILE_NAME: &str = "compiler_digests.json";
const PROFILE_DIGESTS_FILE_NAME: &str = "profile_digests.json";
const MAX_PROFILE_MEM_CACHE_ENTRIES: usize = 1024;
const DEFAULT_ACTION_CACHE_MAX_MB: u64 = 4096;
const ACTION_CACHE_MAX_BYTES_ENV: &str = "LAYR_ACTION_CACHE_MAX_BYTES";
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
    if line.len() <= max_bytes {
        return line.to_string();
    }
    let end = line.floor_char_boundary(max_bytes.saturating_sub(3).min(line.len()));
    format!("{}...", &line[..end])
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_remote_error: Option<String>,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_remote_error: Option<String>,
    pub misses: u64,
    pub passthroughs: u64,
    #[serde(default)]
    pub passthrough_reasons: BTreeMap<String, u64>,
    pub stored_entries: usize,
    pub stored_bytes: u64,
}

pub fn env_flag(name: &str) -> bool {
    std::env::var(name).is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
}

/// Print the passthrough reason when `LAYR_CC_EXPLAIN=1` is set in the compiler's environment.
pub fn explain_passthrough(reason: &str) {
    if env_flag(EXPLAIN_ENV) {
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
    #[serde(default)]
    pub action_cache_max_bytes: Option<u64>,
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
        let env = CODEGEN_ENV_VARS.iter().filter_map(|&var| Some((var.to_string(), std::env::var(var).ok()?))).collect();
        Self {
            cwd,
            env,
            disable_direct: env_flag("LAYR_CC_DISABLE_DIRECT"),
            action_cache_max_bytes: env_action_cache_max_bytes(),
        }
    }

    /// Give `cmd` exactly the captured codegen variables, whatever this process has set.
    fn apply_env(cmd: &mut Command, env: &BTreeMap<String, String>) {
        for &var in CODEGEN_ENV_VARS {
            match env.get(var) {
                Some(val) => cmd.env(var, val),
                None => cmd.env_remove(var),
            };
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    framework_trace: Option<Box<clang::TraceState>>,
    #[serde(default)]
    depfile: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    plugin_inputs: Vec<(String, Vec<(usize, String)>)>,
    #[serde(default)]
    action_cache_max_bytes: Option<u64>,
}

#[derive(Clone, Debug)]
pub enum ActionLookupOutcome {
    Hit {
        key: String,
        object_id: ObjectId,
    },
    Miss(Box<PreparedCompileMiss>),
    /// The command runs uncached. `reason` names the first obstacle, such as an unsupported flag.
    Passthrough {
        reason: String,
    },
}

fn passthrough(db: &ProjectDb, reasons: Vec<String>) -> Result<ActionLookupOutcome> {
    let _ = bump_counter(db, CounterKind::Passthrough(&reasons));
    Ok(ActionLookupOutcome::Passthrough { reason: reasons.join("; ") })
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
    pub(crate) fn exec_compiler_detailed(pool: &ObjectPool, db: &ProjectDb, args: &[String]) -> Result<ActionExecOutcome> {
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
            Err(reasons) => return passthrough(db, reasons),
        };

        let abs_input = resolve_under(&ctx.cwd, &parsed.input_file);
        let raw_source = fs::read(&abs_input).with_context(|| format!("read input source {}", abs_input.display()))?;
        if contains_time_macro(&raw_source) {
            return passthrough(db, vec!["source uses __DATE__, __TIME__ or __TIMESTAMP__".into()]);
        }

        let Some(version) = compiler_version_fingerprint(db, compiler, &ctx.cwd, &ctx.env) else {
            return passthrough(db, vec!["compiler --version failed".into()]);
        };

        // argv[0] selects the language and ABI even when clang and clang++
        // resolve to the same executable and report identical versions.
        let version = format!("{compiler}\0{version}");

        let frameworks = clang::frameworks(&parsed.canonical_args);
        let direct = !ctx.disable_direct && parsed.allows_direct_mode();
        let source_hash = blake3::hash(&raw_source);
        let direct_key = compute_direct_key(&version, &parsed, &source_hash, ctx);
        if direct && let Some((key, object_id)) = try_direct_mode_hit(pool, db, &parsed, &direct_key, ctx, remote)? {
            return Ok(ActionLookupOutcome::Hit { key, object_id });
        }

        // Keep the preprocessed key identical for response files and plain argv.
        let Some(pp) = run_preprocessor(compiler, &parsed, ctx, frameworks) else {
            return passthrough(db, vec!["preprocessor failed".into()]);
        };
        let Some(key) = compute_action_key(&version, &parsed, &pp, &source_hash, ctx) else {
            return passthrough(db, vec!["dependency list unreadable".into()]);
        };
        let dep_file = parsed.dep_file.clone();
        let prepared = PreparedCompileMiss::new(parsed, pp, ctx, key.clone(), direct_key, direct);
        let cap = effective_action_cache_budget(db, &ctx.cwd, ctx.action_cache_max_bytes);
        let restore = |obj_bytes: &[u8], store_local: bool| -> Result<()> {
            restore_cc_outputs(&ctx.cwd, dep_file.as_deref(), prepared.depfile.as_deref(), &prepared.output_file, obj_bytes)?;
            if store_local {
                let mlen = match store_direct_manifest(pool, db, &prepared, cap) {
                    Ok(DirectStoreOutcome::Stored(n)) => n,
                    _ => 0,
                };
                if mlen > 0 {
                    let obj_len = encode_artifact(obj_bytes).len() as u64;
                    prune_action_budget(db, cap, &[(&prepared.action_key, obj_len), (&prepared.direct_key, mlen)]);
                }
            }
            Ok(())
        };

        if let Some(object_id) = lookup_or_fetch_artifact(pool, db, remote, ctx, &key, None, &restore)? {
            return Ok(ActionLookupOutcome::Hit { key, object_id });
        }

        Ok(ActionLookupOutcome::Miss(Box::new(prepared)))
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
            || !prepared
                .plugin_inputs
                .iter()
                .all(|(val, expected)| observe_plugin_value(db, &prepared.cwd, "", val).ok().as_ref() == Some(expected))
        {
            return Ok(None);
        }
        let abs_output = resolve_under(&prepared.cwd, &prepared.output_file);
        if !abs_output.is_file() {
            return Ok(None);
        }
        let obj_bytes = fs::read(&abs_output).with_context(|| format!("read compiled object {}", abs_output.display()))?;
        let payload = encode_artifact(&obj_bytes);
        let stored_len = payload.len() as u64;
        let cap = effective_action_cache_budget(db, &prepared.cwd, prepared.action_cache_max_bytes);
        if cap.is_some_and(|c| stored_len > c) {
            prune_action_budget(db, cap, &[]);
            return Ok(Some((prepared.action_key.clone(), ObjectPool::blob_object_id(&payload)?, payload)));
        }
        let oid = pool.put_blob(&payload)?;
        upsert_action_row(db, &prepared.action_key, &oid, stored_len as i64)?;
        let manifest_len = match store_direct_manifest(pool, db, prepared, cap) {
            Ok(DirectStoreOutcome::Stored(n)) => n,
            _ => 0,
        };
        prune_action_budget(db, cap, &[(&prepared.action_key, stored_len), (&prepared.direct_key, manifest_len)]);
        Ok(Some((prepared.action_key.clone(), oid, payload)))
    }

    /// Record attempted remote RPC failures and their most recent concise reason.
    pub fn record_remote_errors(db: &ProjectDb, errors: &RemoteActionErrors) {
        if errors.count > 0 {
            let _ = bump_counter(db, CounterKind::RemoteError(errors));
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
        let (compiler, compiler_args) = (&args[0], &args[1..]);
        let ctx = ActionExecCtx::from_current_process();

        match Self::lookup_in_ctx(pool, db, args, &ctx, remote)? {
            ActionLookupOutcome::Hit { key, object_id } => Ok(ActionExecOutcome::Hit { key, object_id }),
            ActionLookupOutcome::Passthrough { reason } => {
                explain_passthrough(&reason);
                Ok(ActionExecOutcome::Passthrough { exit_code: run_passthrough(compiler, compiler_args)? })
            }
            ActionLookupOutcome::Miss(prepared) => {
                let exit_code = run_passthrough(compiler, compiler_args)?;
                let stored = if exit_code == 0 {
                    Self::store_prepared(pool, db, &prepared).ok().flatten()
                } else {
                    let _ = bump_counter(db, CounterKind::Miss);
                    None
                };
                let Some((key, object_id, payload)) = stored else {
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
        let PersistedCounters {
            hits,
            direct_hits,
            remote_hits,
            remote_errors,
            last_remote_error,
            misses,
            passthroughs,
            passthrough_reasons,
        } = read_json_file(&db.path().with_file_name(STATS_FILE_NAME));
        let (stored_entries, stored_bytes) = db.read(|conn| {
            Ok(conn.query_row("SELECT COUNT(*), COALESCE(SUM(bytes), 0) FROM action_cache WHERE key LIKE 'cc:%'", [], |r| {
                Ok((r.get::<_, i64>(0)?.max(0) as usize, r.get::<_, i64>(1)?.max(0) as u64))
            })?)
        })?;
        Ok(ActionCacheStats {
            hits,
            direct_hits,
            remote_hits,
            remote_errors,
            misses,
            passthroughs,
            passthrough_reasons,
            stored_entries,
            stored_bytes,
            last_remote_error: last_remote_error.as_deref().map(|s| truncate_diagnostic(s, MAX_REMOTE_ERROR_BYTES)),
        })
    }

    /// Reset hit/miss/passthrough counters and remote error diagnostics to zero.
    pub fn zero_stats(db: &ProjectDb) -> Result<()> {
        update_counters(db, |c| *c = PersistedCounters::default())
    }
}

pub(super) fn env_action_cache_max_bytes() -> Option<u64> {
    std::env::var(ACTION_CACHE_MAX_BYTES_ENV).ok().and_then(|raw| raw.trim().parse::<u64>().ok())
}

fn load_action_cache_cfg(db: &ProjectDb, cwd: &Path) -> layr_core::config::ActionCacheDecl {
    db.path().parent().map(|p| layr_core::RepoConfig::load_action_cache(p, cwd)).unwrap_or_default()
}

fn global_cache_unlimited(db: &ProjectDb) -> bool {
    let Some(home) = db.path().parent().and_then(Path::parent).and_then(Path::parent) else {
        return false;
    };
    let path = home.join("config.toml");
    let Ok(text) = fs::read_to_string(path) else {
        return false;
    };
    toml::from_str::<layr_core::GlobalConfig>(&text).is_ok_and(|cfg| cfg.defaults.cache_limit_gb == 0)
}

pub(super) fn effective_action_cache_budget(db: &ProjectDb, cwd: &Path, override_bytes: Option<u64>) -> Option<u64> {
    if let Some(bytes) = override_bytes {
        return (bytes > 0).then_some(bytes);
    }
    if let Some(mb) = load_action_cache_cfg(db, cwd).max_mb {
        return (mb > 0).then(|| mb.saturating_mul(1024 * 1024));
    }
    if global_cache_unlimited(db) {
        return None;
    }
    Some(DEFAULT_ACTION_CACHE_MAX_MB.saturating_mul(1024 * 1024))
}

pub(super) fn action_row_bytes(db: &ProjectDb, key: &str) -> u64 {
    db.query_opt("SELECT bytes FROM action_cache WHERE key = ?1", [key], |r| r.get::<_, i64>(0))
        .ok()
        .flatten()
        .unwrap_or(0)
        .max(0) as u64
}

pub(super) fn prune_action_budget(db: &ProjectDb, cap: Option<u64>, items: &[(&str, u64)]) {
    let Some(cap) = cap else { return };
    let (mut keep, mut used) = (Vec::new(), 0u64);
    for &(key, bytes) in items {
        if bytes > 0 && used.saturating_add(bytes) <= cap {
            used = used.saturating_add(bytes);
            keep.push(key);
        }
    }
    let target = if cap >= 1024 * 1024 { cap - cap / 10 } else { cap };
    let _ = db.prune_action_cache_to_bytes_keeping(cap, target, &keep);
}

#[cfg(test)]
pub(super) fn enforce_action_cache_budget(db: &ProjectDb, cwd: &Path, override_bytes: Option<u64>, keep: &[&str]) {
    if let Some(cap) = effective_action_cache_budget(db, cwd, override_bytes) {
        let target = if cap >= 1024 * 1024 { cap - cap / 10 } else { cap };
        let _ = db.prune_action_cache_to_bytes_keeping(cap, target, keep);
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

impl ParsedCompile {
    fn allows_direct_mode(&self) -> bool {
        self.direct_allowed
            && self.response_files.is_empty()
            && (!clang::frameworks(&self.canonical_args) || clang::supported(&self.canonical_args))
    }
}

struct PreprocessResult {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    depfile: String,
    dependencies: Vec<String>,
}

impl PreparedCompileMiss {
    /// Keeps the dependency list for a direct manifest only when the source is `eligible` and
    /// any framework search was traced completely.
    fn new(
        parsed: ParsedCompile,
        pp: PreprocessResult,
        ctx: &ActionExecCtx,
        action_key: String,
        direct_key: String,
        eligible: bool,
    ) -> Self {
        let frameworks = clang::frameworks(&parsed.canonical_args);
        let isysroot = extract_isysroot(&parsed.canonical_args, &ctx.cwd);
        let content_paths: Vec<PathBuf> = parsed
            .content_paths
            .iter()
            .filter_map(|flag| file_flag(CONTENT_FLAGS, flag).map(|(_, raw)| resolve_under(&ctx.cwd, Path::new(raw))))
            .collect();
        let framework_trace = if eligible && frameworks {
            let sdk = ctx.env.get("SDKROOT").map(String::as_str);
            clang::trace(
                &ctx.cwd,
                &parsed.input_file,
                &pp.dependencies,
                &pp.stdout,
                &pp.stderr,
                sdk,
                isysroot.as_deref(),
                &content_paths,
            )
            .map(Box::new)
        } else {
            None
        };
        Self {
            response_files: parsed.response_files,
            action_key,
            direct_key,
            cwd: ctx.cwd.clone(),
            input_file: parsed.input_file,
            output_file: parsed.output_file,
            canonical_args: parsed.canonical_args,
            dep_paths: (eligible && (!frameworks || framework_trace.is_some())).then_some(pp.dependencies),
            framework_search: None,
            framework_trace,
            depfile: parsed.dep_file.is_some().then_some(pp.depfile),
            plugin_inputs: parsed
                .plugin_args
                .into_iter()
                .filter(|(flag, val, _)| flag != "-add-plugin" && !val.is_empty())
                .map(|(_, val, files)| (val, files))
                .collect(),
            action_cache_max_bytes: ctx.action_cache_max_bytes,
        }
    }
}

pub(super) fn bin_stem_lower(tok: &str) -> String {
    let base = Path::new(tok).file_name().and_then(|s| s.to_str()).unwrap_or("").to_ascii_lowercase();
    base.strip_suffix(".exe").unwrap_or(&base).to_string()
}

fn is_supported_cc_binary(compiler: &str) -> bool {
    let base = bin_stem_lower(compiler);
    matches!(base.as_str(), "clang" | "clang++" | "cc" | "c++" | "gcc" | "g++")
        || ["clang-", "clang++-", "gcc-", "g++-"].iter().any(|p| base.starts_with(p))
}

fn is_clang_driver(compiler: &str) -> bool {
    Path::new(compiler).file_name().and_then(|s| s.to_str()).is_some_and(|base| base.starts_with("clang"))
}

fn is_c_cpp_source(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| matches!(ext, "c" | "cc" | "cpp" | "cxx" | "C" | "m" | "mm" | "i" | "ii"))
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

// Deterministic integrated-assembler flags that only alter relocation encoding or debug compilation dir.
fn assembler_flag(arg: &str) -> Option<bool> {
    let rest = arg.strip_prefix("-Wa,")?;
    if rest.is_empty() {
        return None;
    }
    let mut iter = rest.split(',');
    let mut has_comp_dir = false;
    while let Some(opt) = iter.next() {
        match opt {
            "--crel" | "--no-crel" | "--allow-experimental-crel" => {}
            "-fdebug-compilation-dir" => {
                if iter.next().is_none_or(str::is_empty) {
                    return None;
                }
                has_comp_dir = true;
            }
            _ => return None,
        }
    }
    Some(has_comp_dir)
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

fn observe_plugin_value(db: &ProjectDb, cwd: &Path, next: &str, val: &str) -> Result<Vec<(usize, String)>, String> {
    let mut files = Vec::new();
    for (offset, cand) in plugin_path_candidates(val) {
        let abs = resolve_under(cwd, Path::new(cand));
        match fs::metadata(&abs) {
            Ok(meta) if meta.is_file() => {
                let digest = profile_input_digest(db, &abs).ok_or_else(|| format!("unreadable file in -Xclang {next}"))?;
                files.push((offset, digest));
            }
            Ok(_) => return Err(format!("non-file path in -Xclang {next}")),
            Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {}
            Err(_) => return Err(format!("inaccessible path in -Xclang {next}")),
        }
    }
    Ok(files)
}

fn parse_xclang_plugin(
    db: &ProjectDb,
    compiler: &str,
    args: &[String],
    i: usize,
    next: &str,
    step1: usize,
    cwd: &Path,
    plugins: &[String],
    plugin_args: &mut Vec<(String, String, Vec<(usize, String)>)>,
) -> Result<usize, (String, usize)> {
    let xflag = format!("-Xclang {next}");
    let Some((val, step2)) = xclang_next(args, i + step1) else {
        return Err((unsupported(&xflag), step1));
    };
    let consumed = step1 + step2;
    if !is_clang_driver(compiler) {
        return Err((unsupported(&xflag), consumed));
    }
    let is_add = next == "-add-plugin";
    let plugin = if is_add { val } else { next.strip_prefix("-plugin-arg-").unwrap_or("") };
    if plugin.is_empty() || !plugins.iter().any(|p| p == plugin) {
        return Err((unsupported(&if is_add { format!("-Xclang -add-plugin {val}") } else { xflag }), consumed));
    }
    let obs = if is_add { Vec::new() } else { observe_plugin_value(db, cwd, next, val).map_err(|e| (e, consumed))? };
    plugin_args.push((next.into(), val.to_string(), obs));
    Ok(consumed)
}

// Read-only profiles. The spelling of the path is covered by recorded_args
// whenever it can appear in the object.
const PROFILE_FLAGS: [&str; 3] = ["-fprofile-use=", "-fprofile-instr-use=", "-fprofile-sample-use="];
// Other files the compiler reads. The original spelling stays in the -E command,
// so the replayed depfile names the same files.
const CONTENT_FLAGS: [&str; 3] = ["--warning-suppression-mappings=", "-fsanitize-ignorelist=", "-fsanitize-blacklist="];

// Flags that name a file the compiler reads. The key holds the file's
// contents, so two checkouts with the same file share objects.
fn file_flag<'a>(flags: [&'static str; 3], arg: &'a str) -> Option<(&'static str, &'a str)> {
    flags.into_iter().find_map(|prefix| arg.strip_prefix(prefix).filter(|rest| !rest.is_empty()).map(|rest| (prefix, rest)))
}

// Languages that compile to one object, as selected by -x.
fn supported_language(lang: &str) -> bool {
    matches!(lang, "c" | "c++" | "objective-c" | "objective-c++" | "none")
}

fn unsupported(flag: &str) -> String {
    const MAX: usize = 120;
    let end = flag.floor_char_boundary(MAX.min(flag.len()));
    let tail = if end < flag.len() { "..." } else { "" };
    format!("unsupported flag {}{tail}", &flag[..end])
}

fn parse_cacheable_compile(db: &ProjectDb, compiler: &str, args: &[String], cwd: &Path) -> Result<ParsedCompile, Vec<String>> {
    if !is_supported_cc_binary(compiler) {
        return Err(vec!["not a C/C++ compiler driver".into()]);
    }

    let (args, response_files) = ResponseFiles::expand(args, cwd).ok_or_else(|| vec!["unsupported response file".into()])?;
    let is_clang = is_clang_driver(compiler);
    let mut obstacles: Vec<String> = Vec::new();
    let mut push_obstacle = |reason: String| {
        if !obstacles.contains(&reason) {
            obstacles.push(reason);
        }
    };
    let mut saw_unknown = false;
    let mut has_c = false;
    let mut explicit_compilation_dir = false;
    let mut has_sys_header_deps = false;
    let mut direct_allowed = true;
    let (mut g_record, mut f_record) = (false, false);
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
    let mut ac_cfg = None;

    let mut i = 0usize;
    while i < args.len() {
        let a = &args[i];
        let content = file_flag(CONTENT_FLAGS, a);
        if let Some((prefix, raw_path)) = content.or_else(|| file_flag(PROFILE_FLAGS, a)) {
            let abs = resolve_under(cwd, Path::new(raw_path));
            if let Some(digest) = profile_input_digest(db, &abs) {
                canonical_args.push(format!("{prefix}blake3:{digest}"));
                if content.is_some() {
                    preprocess_args.push(a.clone());
                    content_paths.push(a.clone());
                }
            } else {
                push_obstacle(format!("unreadable file in {prefix}"));
            }
            i += 1;
            continue;
        }
        if a == "-c" {
            has_c = true;
            i += 1;
            continue;
        }
        if (output_spelling.is_some() && a.starts_with("-o")) || (dep_file.is_some() && a.starts_with("-MF")) {
            return Err(vec!["repeated -o or -MF".into()]);
        }
        if let Some((flag, rest)) = ["-o", "-MF", "-MT", "-MQ"].into_iter().find_map(|f| a.strip_prefix(f).map(|r| (f, r))) {
            let val = if rest.is_empty() {
                let Some(v) = args.get(i + 1) else {
                    return Err(vec![format!("flag {a} without a value")]);
                };
                i += 1;
                v.as_str()
            } else {
                rest
            };
            match flag {
                "-o" => output_spelling = Some(val.to_string()),
                "-MF" => dep_file = Some(PathBuf::from(val)),
                _ => dep_target_flags.extend([flag.to_string(), val.to_string()]),
            }
            i += 1;
            continue;
        }
        if matches!(a.as_str(), "-MD" | "-MMD" | "-MP") {
            if a != "-MP" && std::mem::replace(&mut has_md, true) {
                return Err(vec!["repeated -MD or -MMD".into()]);
            }
            dep_flags.push(a.clone());
            i += 1;
            continue;
        }

        if a.starts_with("-M") {
            saw_unknown = true;
            push_obstacle(unsupported(a));
            i += 1;
            continue;
        }
        // The rest stays in place, `step` arguments at a time, in both the key and the -E command.
        let step = if a == "-mllvm" {
            let Some(next) = args.get(i + 1) else {
                return Err(vec![format!("flag {a} without a value")]);
            };
            if !flags::mllvm(next) {
                push_obstacle(unsupported(&format!("-mllvm {next}")));
                i += 2;
                continue;
            }
            2
        } else if a == "-Xclang" || a.starts_with("-Xclang=") {
            let Some((next, step)) = xclang_next(&args, i) else {
                return Err(vec![if a == "-Xclang" { format!("flag {a} without a value") } else { unsupported(a) }]);
            };
            if flags::xclang(next) {
                if next == "-sys-header-deps" {
                    has_sys_header_deps = true;
                }
                step
            } else if next == "-target-feature" {
                let Some((feat, step2)) = xclang_next(&args, i + step) else {
                    push_obstacle(unsupported(&format!("-Xclang {next}")));
                    i += step;
                    continue;
                };
                if !xclang_target_feature(feat) {
                    push_obstacle(unsupported(&format!("-Xclang {next} -Xclang {feat}")));
                    i += step + step2;
                    continue;
                }
                step + step2
            } else if next == "-add-plugin" || next.starts_with("-plugin-arg-") {
                let cfg = ac_cfg.get_or_insert_with(|| load_action_cache_cfg(db, cwd));
                match parse_xclang_plugin(db, compiler, &args, i, next, step, cwd, &cfg.clang_plugins, &mut plugin_args) {
                    Ok(consumed) => i += consumed,
                    Err((reason, consumed)) => {
                        push_obstacle(reason);
                        i += consumed;
                    }
                }
                continue;
            } else {
                push_obstacle(if step == 1 { unsupported(a) } else { unsupported(&format!("-Xclang {next}")) });
                i += step;
                continue;
            }
        } else if let Some(lang) = a.strip_prefix("-x").filter(|lang| !lang.is_empty()) {
            if !supported_language(lang) {
                push_obstacle(unsupported(a));
                i += 1;
                continue;
            }
            1
        } else if flag_takes_separate_arg(a) {
            let Some(next) = args.get(i + 1) else {
                return Err(vec![format!("flag {a} without a value")]);
            };
            if a == "-x" && !supported_language(next) {
                push_obstacle(unsupported(&format!("-x {next}")));
                i += 2;
                continue;
            }
            2
        } else if !a.starts_with('-') {
            // A language switch such as -x only affects subsequent inputs, so the source keeps its position.
            if input_file.replace(PathBuf::from(a)).is_some() && !saw_unknown {
                return Err(vec!["more than one input file".into()]);
            }
            1
        } else if let Some(("-fdebug-compilation-dir" | "-ffile-compilation-dir", dir)) = a.split_once('=') {
            explicit_compilation_dir = !dir.is_empty();
            1
        } else if a.strip_prefix("--gcc-toolchain=").is_some_and(|v| !v.is_empty()) {
            // Clang selects the highest GCC version under this root dynamically, so
            // direct manifests cannot validate new sibling versions; use -E hits only.
            direct_allowed = false;
            1
        } else if let Some(has_comp_dir) = assembler_flag(a) {
            if has_comp_dir {
                explicit_compilation_dir = true;
            }
            canonical_args.push(a.clone());
            i += 1;
            continue;
        } else if flags::driver(a, is_clang) {
            match a.as_str() {
                "-grecord-command-line" | "-grecord-gcc-switches" => g_record = true,
                "-gno-record-command-line" | "-gno-record-gcc-switches" => g_record = false,
                "-frecord-command-line" | "-frecord-gcc-switches" => f_record = true,
                "-fno-record-command-line" | "-fno-record-gcc-switches" => f_record = false,
                _ => {}
            }
            1
        } else {
            let cfg = ac_cfg.get_or_insert_with(|| load_action_cache_cfg(db, cwd));
            use flags::AllowVerdict::*;
            match flags::check_user_allowed(a, &cfg.allow_flags) {
                Admitted => 1,
                verdict => {
                    saw_unknown = true;
                    let msg = match verdict {
                        DeniedHazard => format!("denied hazard flag {a} (cannot be admitted via allow_flags)"),
                        NotListed | Admitted => unsupported(a),
                    };
                    push_obstacle(msg);
                    i += 1;
                    continue;
                }
            }
        };
        canonical_args.extend_from_slice(&args[i..i + step]);
        preprocess_args.extend_from_slice(&args[i..i + step]);
        i += step;
    }

    if !has_c {
        return Err(vec!["no -c".into()]);
    }
    if !obstacles.is_empty() {
        return Err(obstacles);
    }
    let input_file = input_file.ok_or_else(|| vec!["no input file".into()])?;
    if !is_c_cpp_source(&input_file) {
        let ext = input_file.extension().map(|e| e.to_string_lossy()).unwrap_or_default();
        return Err(vec![format!("input is not a C/C++ source (.{ext})")]);
    }
    if !resolve_under(cwd, &input_file).is_file() {
        return Err(vec!["input file not found".into()]);
    }
    let output_spelling = output_spelling.ok_or_else(|| vec!["no -o".into()])?;
    let output_file = PathBuf::from(&output_spelling);
    if !has_md && (dep_file.is_some() || !dep_flags.is_empty() || !dep_target_flags.is_empty()) {
        return Err(vec!["dependency flags without -MD or -MMD".into()]);
    }
    if output_file == Path::new("-") || dep_file.as_deref() == Some(Path::new("-")) {
        return Err(vec!["output to stdout".into()]);
    }
    if has_md {
        dep_file.get_or_insert_with(|| output_file.with_extension("d"));
    }
    if dep_file.as_ref().is_some_and(|p| resolve_under(cwd, p) == resolve_under(cwd, &output_file)) {
        return Err(vec!["depfile is the object file".into()]);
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
        is_clang,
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

fn extract_isysroot(canonical_args: &[String], cwd: &Path) -> Option<PathBuf> {
    let mut args = canonical_args.iter();
    let mut found = None;
    while let Some(arg) = args.next() {
        if arg == "-isysroot" {
            if let Some(next) = args.next() {
                found = Some(resolve_under(cwd, Path::new(next)));
            }
        } else if let Some(rest) = arg.strip_prefix("--sysroot=") {
            if !rest.is_empty() {
                found = Some(resolve_under(cwd, Path::new(rest)));
            }
        } else if arg == "--sysroot" {
            if let Some(next) = args.next() {
                found = Some(resolve_under(cwd, Path::new(next)));
            }
        } else if matches!(arg.as_str(), "-mllvm" | "-Xclang") || flag_takes_separate_arg(arg) {
            args.next();
        }
    }
    found
}

fn run_preprocessor(compiler: &str, parsed: &ParsedCompile, ctx: &ActionExecCtx, trace: bool) -> Option<PreprocessResult> {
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
    compiler: &str,
    parsed: &ParsedCompile,
    ctx: &ActionExecCtx,
    mode: &str,
    trace: bool,
) -> Option<(std::process::Output, String)> {
    let mut cmd = layr_objects::fsutil::user_exec_cmd(compiler);
    cmd.current_dir(&ctx.cwd).arg("-E");
    ActionExecCtx::apply_env(&mut cmd, &ctx.env);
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

fn hash_terminated(hasher: &mut blake3::Hasher, bytes: &[u8]) {
    hasher.update(bytes).update(b"\0");
}

fn hash_sized(hasher: &mut blake3::Hasher, bytes: &[u8]) {
    hasher.update(&(bytes.len() as u64).to_le_bytes()).update(bytes);
}

fn compile_key(domain: &[u8], version: &str, parsed: &ParsedCompile, ctx: &ActionExecCtx, include_cwd: bool) -> blake3::Hasher {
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
            hasher.update(b"env:").update(var.as_bytes()).update(b"=");
            hash_terminated(&mut hasher, val.as_bytes());
        }
    }

    // Output and dependency flags normally do not affect the object.
    // Once embedded, the complete argument sequence is part of its contents.
    if let Some(recorded) = &parsed.recorded_args {
        hasher.update(b"\0recorded\0");
        for arg in recorded {
            hash_terminated(&mut hasher, arg.as_bytes());
        }
    }
    for arg in &parsed.canonical_args {
        hash_terminated(&mut hasher, arg.as_bytes());
    }
    if !parsed.plugin_args.is_empty() {
        hasher.update(b"\0plugins-v2\0");
        for (flag, val, files) in &parsed.plugin_args {
            hash_sized(&mut hasher, flag.as_bytes());
            hash_sized(&mut hasher, val.as_bytes());
            hasher.update(&(files.len() as u64).to_le_bytes());
            for (offset, digest) in files {
                hash_sized(&mut hasher, &val.as_bytes()[*offset..]);
                hasher.update(digest.as_bytes());
            }
        }
    }
    hasher
}

fn compute_action_key(
    version: &str,
    parsed: &ParsedCompile,
    pp: &PreprocessResult,
    source_hash: &blake3::Hash,
    ctx: &ActionExecCtx,
) -> Option<String> {
    let mut hasher = compile_key(b"layr-cc-v4\0", version, parsed, ctx, !parsed.explicit_compilation_dir);
    hash_sized(&mut hasher, &pp.stdout);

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

fn compute_direct_key(version: &str, parsed: &ParsedCompile, source_hash: &blake3::Hash, ctx: &ActionExecCtx) -> String {
    // A manifest names absolute headers, even with remapped debug paths.
    // Older framework manifests lack the negative lookups. Keep unrelated hits warm.
    let domain = if clang::frameworks(&parsed.canonical_args) { b"layr-cc-direct-v7\0" } else { b"layr-cc-direct-v6\0" };
    let mut hasher = compile_key(domain, version, parsed, ctx, true);
    // Direct hits replay the exact depfile. Object reuse across other target names
    // remains possible through the preprocessed key.
    hasher.update(b"\0deps\0");
    for flag in parsed.dep_flags.iter().chain(&parsed.dep_target_flags) {
        hash_terminated(&mut hasher, flag.as_bytes());
    }
    if parsed.dep_file.is_some() && parsed.dep_target_flags.is_empty() {
        hash_terminated(&mut hasher, parsed.output_spelling.as_bytes());
    }
    // Empty for every command that was cacheable before, so those keys stay the same.
    if !parsed.content_paths.is_empty() {
        hasher.update(b"\0content-paths\0");
        for flag in &parsed.content_paths {
            hash_terminated(&mut hasher, flag.as_bytes());
        }
    }
    hasher.update(source_hash.as_bytes());
    format!("dm:{}", hex::encode(hasher.finalize().as_bytes()))
}

fn extract_include_search_dirs(input_file: &Path, canonical_args: &[String], cwd: &Path) -> Vec<PathBuf> {
    let mut dirs = vec![resolve_under(cwd, input_file.parent().unwrap_or(Path::new("")))];
    let mut args = canonical_args.iter();
    while let Some(arg) = args.next() {
        let Some(rest) = ["-I", "-isystem", "-iquote", "-idirafter"].iter().find_map(|prefix| arg.strip_prefix(prefix)) else {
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
    for_each_makefile_prereq(text, true, true, |tok| {
        deps.push(tok.to_owned());
        false
    });
    deps
}

fn insert_collapsed_absent_probe(shadow_set: &mut BTreeSet<String>, dir: &Path, relative: &Path) {
    let mut cur = dir.to_path_buf();
    for comp in relative.components() {
        cur.push(comp);
        if matches!(cur.try_exists(), Ok(false)) {
            shadow_set.insert(cur.to_string_lossy().to_string());
            return;
        }
    }
    shadow_set.insert(cur.to_string_lossy().to_string());
}

fn record_non_framework_probe(
    file: &Path,
    probe: &probes::IncludeProbe,
    search_dirs: &[PathBuf],
    headers: &mut Vec<(String, String)>,
    seen_headers: &mut BTreeSet<PathBuf>,
    shadow_set: &mut BTreeSet<String>,
) -> Option<()> {
    let rel = Path::new(&probe.name);
    let mut candidates: Vec<&Path> = Vec::new();
    let start = if probe.is_next {
        let idx = search_dirs.iter().position(|d| file.starts_with(d))?;
        idx + 1
    } else {
        if probe.is_quoted
            && let Some(parent) = file.parent()
        {
            candidates.push(parent);
        }
        0
    };
    for dir in search_dirs.iter().skip(start) {
        candidates.push(dir.as_path());
    }
    for dir in candidates {
        let cand = dir.join(rel);
        if cand.is_file() {
            if seen_headers.insert(cand.clone()) {
                let bytes = fs::read(&cand).ok()?;
                headers.push((cand.to_string_lossy().to_string(), blake3::hash(&bytes).to_hex().to_string()));
            }
            return Some(());
        }
        insert_collapsed_absent_probe(shadow_set, dir, rel);
    }
    Some(())
}

const DIRECT_UNCACHEABLE_MAX: usize = 16_384;
static DIRECT_UNCACHEABLE: OnceLock<Mutex<HashSet<(String, String)>>> = OnceLock::new();

enum DirectStoreOutcome {
    Stored(u64),
    Uncacheable,
    Retryable,
}

fn direct_uncacheable_set() -> &'static Mutex<HashSet<(String, String)>> {
    DIRECT_UNCACHEABLE.get_or_init(Default::default)
}

#[cfg(test)]
pub(crate) fn is_direct_uncacheable(direct_key: &str, action_key: &str) -> bool {
    let guard = direct_uncacheable_set().lock().unwrap_or_else(|e| e.into_inner());
    guard.contains(&(direct_key.to_owned(), action_key.to_owned()))
}

fn mark_direct_uncacheable(direct_key: &str, action_key: &str) -> DirectStoreOutcome {
    let mut guard = direct_uncacheable_set().lock().unwrap_or_else(|e| e.into_inner());
    if guard.len() >= DIRECT_UNCACHEABLE_MAX {
        guard.clear();
    }
    guard.insert((direct_key.to_owned(), action_key.to_owned()));
    DirectStoreOutcome::Uncacheable
}

fn store_direct_manifest(
    pool: &ObjectPool,
    db: &ProjectDb,
    prepared: &PreparedCompileMiss,
    cap: Option<u64>,
) -> Result<DirectStoreOutcome> {
    // Response-file compiles omit `dep_paths` even though they share keys with plain commands;
    // never memoize them as uncacheable so the plain invocation can still populate `dm:`.
    let Some(dep_paths) = &prepared.dep_paths else {
        return Ok(DirectStoreOutcome::Retryable);
    };
    if direct_uncacheable_set()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains(&(prepared.direct_key.clone(), prepared.action_key.clone()))
    {
        return Ok(DirectStoreOutcome::Uncacheable);
    }
    let mark = || mark_direct_uncacheable(&prepared.direct_key, &prepared.action_key);
    let cwd = &prepared.cwd;
    let abs_input = resolve_under(cwd, &prepared.input_file);
    let mut trace = prepared.framework_trace.clone();
    let is_framework = trace.is_some();
    let search_dirs = if is_framework {
        Vec::new()
    } else if let Some(search) = &prepared.framework_search {
        if !search.unchanged() {
            return Ok(DirectStoreOutcome::Retryable);
        }
        Vec::new()
    } else {
        extract_include_search_dirs(&prepared.input_file, &prepared.canonical_args, cwd)
    };

    let mut headers = Vec::new();
    let mut seen_headers: BTreeSet<PathBuf> = BTreeSet::new();
    let mut shadow_set = BTreeSet::new();

    // Scan the primary source file for literal `__has_include` probes or unsafe constructs.
    let input_bytes = fs::read(&abs_input)?;
    let Some(input_probes) = probes::scan_include_probes(&input_bytes, is_framework) else {
        return Ok(mark());
    };
    for probe in &input_probes {
        if let Some(t) = trace.as_deref_mut() {
            if t.record_probe(&abs_input, probe).is_none() {
                return Ok(mark());
            }
        } else if !is_framework
            && prepared.framework_search.is_none()
            && record_non_framework_probe(&abs_input, probe, &search_dirs, &mut headers, &mut seen_headers, &mut shadow_set)
                .is_none()
        {
            return Ok(mark());
        }
    }

    for dep in dep_paths {
        let abs = resolve_under(cwd, Path::new(dep));
        if abs == abs_input {
            continue;
        }
        let bytes = fs::read(&abs)?;
        if contains_time_macro(&bytes) {
            return Ok(mark());
        }
        let Some(dep_probes) = probes::scan_include_probes(&bytes, is_framework) else {
            return Ok(mark());
        };
        for probe in &dep_probes {
            if let Some(t) = trace.as_deref_mut() {
                if t.record_probe(&abs, probe).is_none() {
                    return Ok(mark());
                }
            } else if !is_framework
                && prepared.framework_search.is_none()
                && record_non_framework_probe(&abs, probe, &search_dirs, &mut headers, &mut seen_headers, &mut shadow_set)
                    .is_none()
            {
                return Ok(mark());
            }
        }
        let digest = blake3::hash(&bytes).to_hex().to_string();

        // The compiler groups -I, -isystem, etc. independently of argv order.
        // For each possible include spelling, record a prefix-collapsed absent probe per dir.
        let mut probe = |relative: &Path| {
            for dir in &search_dirs {
                let candidate = dir.join(relative);
                if candidate != abs {
                    insert_collapsed_absent_probe(&mut shadow_set, dir, relative);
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
        if !matched && let Some(name) = abs.file_name() {
            probe(Path::new(name));
        }
        // Re-open the compiler's spelling on hits so a retargeted symlink invalidates.
        if seen_headers.insert(abs.clone()) {
            headers.push((abs.to_string_lossy().to_string(), digest));
        }
    }

    let framework_search = if let Some(t) = trace {
        let Some(search) = t.finish() else {
            return Ok(mark());
        };
        if !search.unchanged() {
            return Ok(DirectStoreOutcome::Retryable);
        }
        Some(Box::new(search))
    } else {
        prepared.framework_search.clone()
    };

    let manifest = DirectManifest {
        action_key: prepared.action_key.clone(),
        headers,
        shadow_probes: shadow_set.into_iter().collect(),
        framework_search,
        depfile: prepared.depfile.clone(),
    };
    let bytes = serde_json::to_vec(&manifest)?;
    if cap.is_some_and(|c| bytes.len() as u64 > c) {
        return Ok(DirectStoreOutcome::Retryable);
    }
    let oid = pool.put_blob(&bytes)?;
    upsert_action_row(db, &prepared.direct_key, &oid, bytes.len() as i64)?;
    Ok(DirectStoreOutcome::Stored(bytes.len() as u64))
}

/// The manifest stored under `direct_key`, if every lookup and header it recorded is unchanged.
fn load_valid_manifest(
    pool: &ObjectPool,
    db: &ProjectDb,
    canonical_args: &[String],
    direct_key: &str,
) -> Result<Option<DirectManifest>> {
    let Some(oid) = lookup_action_oid(db, direct_key)? else { return Ok(None) };
    let Ok(raw) = pool.get_blob(&oid) else { return Ok(None) };
    let Ok(manifest) = serde_json::from_slice::<DirectManifest>(&raw) else { return Ok(None) };
    // 1. A competing header may now take precedence (`#461` Case 3a).
    let valid = (!clang::frameworks(canonical_args) || manifest.framework_search.as_deref().is_some_and(clang::Search::unchanged))
        && manifest.shadow_probes.iter().all(|probe| matches!(Path::new(probe).try_exists(), Ok(false)))
        // 2. Verify content BLAKE3 of every included header (`#461` Case 5: mtime-restored edits!).
        && manifest.headers.iter().all(|(path, want)| hash_file_blake3_cached(Path::new(path)).is_ok_and(|got| got == *want));
    Ok(valid.then_some(manifest))
}

/// Resolve the compiled `.o` named by a valid direct manifest from local L1 or a remote peer.
fn try_direct_mode_hit(
    pool: &ObjectPool,
    db: &ProjectDb,
    parsed: &ParsedCompile,
    direct_key: &str,
    ctx: &ActionExecCtx,
    remote: Option<&dyn ActionCacheRemote>,
) -> Result<Option<(String, ObjectId)>> {
    let Some(manifest) = load_valid_manifest(pool, db, &parsed.canonical_args, direct_key)? else { return Ok(None) };
    let restore = |obj_bytes: &[u8], _store_local: bool| {
        restore_cc_outputs(&ctx.cwd, parsed.dep_file.as_deref(), manifest.depfile.as_deref(), &parsed.output_file, obj_bytes)
    };
    let found = lookup_or_fetch_artifact(pool, db, remote, ctx, &manifest.action_key, Some(direct_key), &restore)?;
    Ok(found.map(|object_id| (manifest.action_key, object_id)))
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
    ctx: &ActionExecCtx,
    key: &str,
    direct_key: Option<&str>,
    restore: &dyn Fn(&[u8], bool) -> Result<()>,
) -> Result<Option<ObjectId>> {
    let direct = direct_key.is_some();
    if let Some(oid) = lookup_action_oid(db, key)?
        && let Ok(raw) = pool.get_blob(&oid)
        && let Ok(obj_bytes) = decode_artifact(&raw)
    {
        restore(obj_bytes, true)?;
        match direct_key {
            Some(dk) => touch_action_keys(db, &[key, dk]),
            None => touch_action_keys(db, &[key]),
        }
        let _ = bump_counter(db, CounterKind::Hit { direct, remote: None });
        return Ok(Some(oid));
    }
    let Some(rem) = remote else { return Ok(None) };
    let mut res = rem.get_action(key);
    let Some((oid, raw)) = res.hit else {
        ActionCache::record_remote_errors(db, &res.errors);
        return Ok(None);
    };
    let fail = |errors: &mut RemoteActionErrors, msg: &str| {
        errors.count += 1;
        errors.last_error = Some(msg.into());
        ActionCache::record_remote_errors(db, errors);
    };
    let Ok(obj_bytes) = decode_artifact(&raw) else {
        fail(&mut res.errors, "corrupt remote artifact");
        return Ok(None);
    };
    if ObjectPool::blob_object_id(&raw).ok() != Some(oid) {
        fail(&mut res.errors, "remote artifact object id mismatch");
        return Ok(None);
    }
    let cap = effective_action_cache_budget(db, &ctx.cwd, ctx.action_cache_max_bytes);
    let fits_local = cap.is_none_or(|c| raw.len() as u64 <= c);
    let store_res = (|| -> Result<()> {
        if fits_local {
            pool.put_blob(&raw)?;
        }
        restore(obj_bytes, fits_local)?;
        if fits_local {
            upsert_action_row(db, key, &oid, raw.len() as i64)?;
        }
        Ok(())
    })();
    if let Err(err) = store_res {
        ActionCache::record_remote_errors(db, &res.errors);
        return Err(err);
    }
    if fits_local {
        let dm_bytes = direct_key.map_or(0, |dk| action_row_bytes(db, dk));
        prune_action_budget(db, cap, &[(key, raw.len() as u64), (direct_key.unwrap_or(""), dm_bytes)]);
    } else {
        prune_action_budget(db, cap, &[]);
    }
    let _ = bump_counter(db, CounterKind::Hit { direct, remote: Some(&res.errors) });
    Ok(Some(oid))
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct CachedFileDigest {
    #[serde(flatten)]
    key: FileStatKey,
    blake3: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    version_output: Option<String>,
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
    static MEM_CACHE: OnceLock<RwLock<HashMap<PathBuf, (FileStatKey, String)>>> = OnceLock::new();

    let canon = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let now = now_unix();
    let mut file = fs::File::open(&canon).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() {
        return None;
    }
    let stat_key = FileStatKey::of(&meta);
    let safe_to_cache = stat_key.trusted(&file, now);

    let mem = MEM_CACHE.get_or_init(Default::default);
    let remember = |canon: PathBuf, hex: &str| {
        if let Ok(mut guard) = mem.write() {
            if guard.len() >= MAX_PROFILE_MEM_CACHE_ENTRIES {
                guard.clear();
            }
            guard.insert(canon, (stat_key.clone(), hex.to_owned()));
        }
    };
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
        let map: BTreeMap<String, CachedFileDigest> = read_json_file(&cache_path);
        if let Some(entry) = map.get(&path_key)
            && entry.key == stat_key
        {
            remember(canon, &entry.blake3);
            return Some(entry.blake3.clone());
        }
    }

    let digest = hash_open_file_blake3(&mut file).ok()?;
    let stable_after = safe_to_cache && file.metadata().ok().is_some_and(|m2| FileStatKey::of(&m2) == stat_key);
    if stable_after {
        remember(canon, &digest);
        let lock = PROFILE_DIGESTS_LOCK.get_or_init(|| Mutex::new(()));
        if let Ok(_guard) = lock.lock() {
            let mut map: BTreeMap<String, CachedFileDigest> = read_json_file(&cache_path);
            map.insert(path_key, CachedFileDigest { key: stat_key, blake3: digest.clone(), version_output: None });
            write_json_file(&cache_path, &map, "prof");
        }
    }
    Some(digest)
}

// Compiler version probing & live preprocessor execution
// (File BLAKE3 stat-cached hashing lives in `crate::digest_cache`.)

fn probe_compiler_version_live(compiler: &str, cwd: &Path, env: &BTreeMap<String, String>) -> Option<String> {
    let mut cmd = layr_objects::fsutil::user_exec_cmd(compiler);
    cmd.current_dir(cwd).arg("--version");
    ActionExecCtx::apply_env(&mut cmd, env);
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
/// `FileStatKey` (including `ctime`, `dev`, `ino`, `size`, `mtime`) so repeated `layr-cc`
/// invocations spawn ZERO `--version` subprocesses; wrapper scripts are always probed live.
fn compiler_version_fingerprint(db: &ProjectDb, compiler: &str, cwd: &Path, env: &BTreeMap<String, String>) -> Option<String> {
    let path = if Path::new(compiler).components().count() > 1 {
        resolve_under(cwd, Path::new(compiler))
    } else {
        crate::adapters::executable_path(compiler, env.get("PATH")?, cwd)?
    };
    let now = now_unix();
    let resolved = fs::canonicalize(path).ok()?;
    let mut file = fs::File::open(&resolved).ok()?;
    let meta = file.metadata().ok()?;
    let stat_key = FileStatKey::of(&meta);
    let safe_to_cache = stat_key.settled(now);
    let is_native = is_native_executable_binary(&resolved);

    let cache_path = db.path().with_file_name(COMPILER_DIGESTS_FILE_NAME);
    let path_key = format!("{compiler}\0{}", resolved.display());
    let mut map: BTreeMap<String, CachedFileDigest> = read_json_file(&cache_path);

    let cached = safe_to_cache.then(|| map.get(&path_key).filter(|e| e.key == stat_key)).flatten();
    if is_native
        && let Some(entry) = cached
        && let Some(version) = &entry.version_output
    {
        return Some(format!("blake3:{}\n{version}", entry.blake3));
    }
    let known = cached.map(|entry| entry.blake3.clone());
    let combined = probe_compiler_version_live(compiler, cwd, env)?;
    let Some(blake3) = known.or_else(|| hash_open_file_blake3(&mut file).ok()) else {
        return Some(format!("{}|{}|{}\n{combined}", resolved.display(), stat_key.size, stat_key.mtime_secs));
    };
    let fingerprint = format!("blake3:{blake3}\n{combined}");
    if safe_to_cache && (is_native || cached.is_none()) && file.metadata().ok().is_some_and(|m2| FileStatKey::of(&m2) == stat_key)
    {
        let version_output = is_native.then_some(combined);
        map.insert(path_key, CachedFileDigest { key: stat_key, blake3, version_output });
        write_json_file(&cache_path, &map, "comp");
    }
    Some(fingerprint)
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
    let expected = 12usize.checked_add(obj_len).ok_or_else(|| anyhow!("overflow in action cache artifact length"))?;
    if raw.len() != expected {
        bail!("corrupted action cache artifact size");
    }
    Ok(&raw[12..])
}

#[derive(Clone, Copy)]
enum CounterKind<'a> {
    /// `remote` holds the peer failures seen before a peer answered.
    Hit {
        direct: bool,
        remote: Option<&'a RemoteActionErrors>,
    },
    RemoteError(&'a RemoteActionErrors),
    Miss,
    Passthrough(&'a [String]),
}

fn apply_remote_errors(c: &mut PersistedCounters, errors: &RemoteActionErrors) {
    if errors.count > 0 {
        c.remote_errors += errors.count;
        if let Some(r) = &errors.last_error {
            c.last_remote_error = Some(truncate_diagnostic(r, MAX_REMOTE_ERROR_BYTES));
        }
    }
}

fn bump_counter(db: &ProjectDb, kind: CounterKind<'_>) -> Result<()> {
    match kind {
        CounterKind::Hit { .. } => layr_objects::cost::inc(layr_objects::cost::Cost::ActionHits),
        CounterKind::Miss => layr_objects::cost::inc(layr_objects::cost::Cost::ActionMisses),
        CounterKind::Passthrough(_) => layr_objects::cost::inc(layr_objects::cost::Cost::ActionPassthroughs),
        CounterKind::RemoteError(..) => {}
    }
    update_counters(db, |c| match kind {
        CounterKind::Hit { direct, remote } => {
            c.hits += 1;
            c.direct_hits += u64::from(direct);
            if let Some(errors) = remote {
                c.remote_hits += 1;
                apply_remote_errors(c, errors);
            }
        }
        CounterKind::RemoteError(errors) => apply_remote_errors(c, errors),
        CounterKind::Miss => c.misses += 1,
        CounterKind::Passthrough(reasons) => {
            c.passthroughs += 1;
            for reason in reasons {
                let key = if c.passthrough_reasons.contains_key(reason.as_str())
                    || c.passthrough_reasons.len() < MAX_PASSTHROUGH_REASONS
                {
                    reason.as_str()
                } else {
                    OTHER_PASSTHROUGH_REASON
                };
                *c.passthrough_reasons.entry(key.to_string()).or_default() += 1;
            }
        }
    })
}

// Each compiler wrapper is a separate process. Lock a stable sibling because
// the JSON file itself is replaced atomically on every update.
fn update_counters(db: &ProjectDb, mutate: impl FnOnce(&mut PersistedCounters)) -> Result<()> {
    let path = db.path().with_file_name(STATS_FILE_NAME);
    let lock = crate::store::open_lock_rw(&path.with_extension("lock"))?;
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
