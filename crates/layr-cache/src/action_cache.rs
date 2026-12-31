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
pub(crate) mod probes;
pub mod seed;
use crate::cache_common::{
    ResponseFiles, for_each_makefile_prereq, is_native_executable_binary, lookup_action_oid, read_json_file, resolve_under,
    run_passthrough, touch_action_keys, upsert_action_row, write_json_file, write_output_file_atomic,
};
use crate::digest_cache::{
    HeaderFlags, hash_and_scan_file_cached, hash_file_blake3_with_memo, hash_open_file_blake3, stat_and_hash_file,
};
use anyhow::{Context, Result, anyhow, bail};
use layr_core::{ProjectDb, now_unix};
use layr_objects::fsutil::{FileStatKey, user_exec_cmd};
use layr_objects::{ObjectId, ObjectPool};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::env;
use std::fs;
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

const ARTIFACT_MAGIC: &[u8; 4] = b"LCC2";
const STATS_FILE_NAME: &str = "action_cache_stats.json";
const COMPILER_DIGESTS_FILE_NAME: &str = "compiler_digests.json";
const PROFILE_DIGESTS_FILE_NAME: &str = "profile_digests.json";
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

/// Distinct passthrough reasons kept in the stats file. Later reasons count as `other`.
const MAX_PASSTHROUGH_REASONS: usize = 100;
const OTHER_PASSTHROUGH_REASON: &str = "other";
/// Set to `1` to print `layr-cc: passthrough: <reason>` on stderr for each uncached command.
pub const EXPLAIN_ENV: &str = "LAYR_CC_EXPLAIN";

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct ActionCacheStats {
    pub hits: u64,
    pub direct_hits: u64,
    pub remote_hits: u64,
    pub remote_errors: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_remote_error: Option<String>,
    pub misses: u64,
    pub passthroughs: u64,
    pub passthrough_reasons: BTreeMap<String, u64>,
    pub stored_entries: usize,
    pub stored_bytes: u64,
}

#[cfg(test)]
type PersistedCounters = ActionCacheStats;

pub fn env_flag(name: &str) -> bool {
    env::var(name).is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
}

/// Print the passthrough reason when `LAYR_CC_EXPLAIN=1` is set in the compiler's environment.
pub fn explain_passthrough(reason: &str) {
    if env_flag(EXPLAIN_ENV) {
        eprintln!("layr-cc: passthrough: {reason}");
    }
}

#[derive(Serialize, Deserialize)]
struct DirectManifest {
    action_key: String,
    /// `(resolved_header_path, content_blake3_hex)` for every included header.
    headers: Vec<(String, String)>,
    /// Unified compiler search trace (absent paths, directory witnesses, and file identities).
    search: clang::Search,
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
            Self::Miss { exit_code, .. } | Self::Passthrough { exit_code } => *exit_code,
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
        let cwd = env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let env = CODEGEN_ENV_VARS.iter().filter_map(|&var| Some((var.to_string(), env::var(var).ok()?))).collect();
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

/// Pre-compile Direct Mode readiness snapshot captured at lookup time (before the real compiler runs).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
enum DirectPrep {
    Ready(Box<clang::Search>),
    Uncacheable(Option<Box<clang::Search>>),
    Disabled(Option<Box<clang::Search>>),
    #[default]
    Retryable,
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
    #[serde(default)]
    pub source_hash: String,
    #[serde(default)]
    source_stat: Option<FileStatKey>,
    #[serde(default)]
    headers: Vec<(String, String)>,
    #[serde(default)]
    header_stats: Vec<FileStatKey>,
    #[serde(default)]
    direct_prep: DirectPrep,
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

        let pass = |r: &str| passthrough(db, vec![r.into()]);
        let abs_input = resolve_under(&ctx.cwd, &parsed.input_file);
        let (raw_source, source_hash, source_stat) =
            read_source_snapshot(&abs_input).with_context(|| format!("read input source {}", abs_input.display()))?;
        let source_flags = HeaderFlags::scan(&raw_source);
        if source_flags.has_wdate_time || arg_has_wdate_time(&parsed.canonical_args) {
            return pass("source uses __DATE__, __TIME__ or __TIMESTAMP__");
        }

        let Some(version) = compiler_version_fingerprint(db, compiler, &ctx.cwd, &ctx.env) else {
            return pass("compiler --version failed");
        };

        // argv[0] selects the language and ABI even when clang and clang++
        // resolve to the same executable and report identical versions.
        let version = format!("{compiler}\0{version}");

        let direct = !ctx.disable_direct && parsed.allows_direct_mode();
        let clang_pp = parsed.is_clang || version_is_clang(&version);
        let direct_key = compute_direct_key(&version, &parsed, &source_hash, ctx);
        if direct && let Some((key, object_id)) = try_direct_mode_hit(pool, db, &parsed, &direct_key, ctx, remote)? {
            return Ok(ActionLookupOutcome::Hit { key, object_id });
        }

        // Keep the preprocessed key identical for response files, plain argv, and disable_direct.
        let prep_started = SystemTime::now();
        let Some(pp) = run_preprocessor(compiler, &parsed, ctx, parsed.trace_eligible(), clang_pp) else {
            return pass("preprocessor failed");
        };
        if probes::stderr_has_date_time(&pp.stderr) || probes::stdout_has_date_time_pragma(&pp.stdout) {
            return pass("source uses __DATE__, __TIME__ or __TIMESTAMP__");
        }
        let dep_file = parsed.dep_file.clone();
        let prepared = match PreparedCompileMiss::build(
            compiler,
            parsed,
            pp,
            ctx,
            &version,
            direct_key,
            &source_hash,
            source_stat,
            source_flags,
            prep_started,
            direct,
            clang_pp,
        ) {
            BuildOutcome::Ready(p) => p,
            BuildOutcome::TimeMacro => return pass("source uses __DATE__, __TIME__ or __TIMESTAMP__"),
            BuildOutcome::Unreadable => return pass("dependency list unreadable"),
        };
        let key = prepared.action_key.clone();
        let cap = effective_action_cache_budget(db, &ctx.cwd, ctx.action_cache_max_bytes);
        let restore = |obj_bytes: &[u8], store_local: bool| -> Result<()> {
            restore_cc_outputs(&ctx.cwd, dep_file.as_deref(), prepared.depfile.as_deref(), &prepared.output_file, obj_bytes)?;
            if store_local {
                let mlen = store_direct_bytes(pool, db, &prepared, cap);
                if mlen > 0 {
                    let obj_len = encode_artifact(obj_bytes).len() as u64;
                    prune_action_budget(db, cap, &[(&prepared.action_key, obj_len), (&prepared.direct_key, mlen)]);
                }
            }
            Ok(())
        };

        if !matches!(prepared.direct_prep, DirectPrep::Retryable)
            && let Some(object_id) = lookup_or_fetch_artifact(pool, db, remote, ctx, &key, None, &restore)?
        {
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
            || !prepared
                .plugin_inputs
                .iter()
                .all(|(val, expected)| observe_plugin_value(db, &prepared.cwd, "", val).ok().as_ref() == Some(expected))
        {
            return Ok(None);
        }
        let abs_output = resolve_under(&prepared.cwd, &prepared.output_file);
        if !abs_output.is_file() || !inputs_unchanged(prepared) {
            return Ok(None);
        }
        let obj_bytes = fs::read(&abs_output).with_context(|| format!("read compiled object {}", abs_output.display()))?;
        let cap = effective_action_cache_budget(db, &prepared.cwd, prepared.action_cache_max_bytes);
        let (local, oid, payload) = store_cc_object(pool, db, &prepared.action_key, &obj_bytes, cap)?;
        if local {
            let manifest_len = store_direct_bytes(pool, db, prepared, cap);
            prune_action_budget(db, cap, &[(&prepared.action_key, payload.len() as u64), (&prepared.direct_key, manifest_len)]);
        }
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
        let mut s: ActionCacheStats = read_json_file(&db.path().with_file_name(STATS_FILE_NAME));
        (s.stored_entries, s.stored_bytes) = db.read(|conn| {
            Ok(conn.query_row("SELECT COUNT(*), COALESCE(SUM(bytes), 0) FROM action_cache WHERE key LIKE 'cc:%'", [], |r| {
                Ok((r.get::<_, i64>(0)?.max(0) as usize, r.get::<_, i64>(1)?.max(0) as u64))
            })?)
        })?;
        s.last_remote_error = s.last_remote_error.as_deref().map(|e| truncate_diagnostic(e, MAX_REMOTE_ERROR_BYTES));
        Ok(s)
    }

    /// Reset hit/miss/passthrough counters and remote error diagnostics to zero.
    pub fn zero_stats(db: &ProjectDb) -> Result<()> {
        update_counters(db, |c| *c = ActionCacheStats::default())
    }
}

fn env_action_cache_max_bytes() -> Option<u64> {
    env::var(ACTION_CACHE_MAX_BYTES_ENV).ok().and_then(|raw| raw.trim().parse::<u64>().ok())
}

fn load_action_cache_cfg(db: &ProjectDb, cwd: &Path) -> layr_core::config::ActionCacheDecl {
    db.path().parent().map(|p| layr_core::RepoConfig::load_action_cache(p, cwd)).unwrap_or_default()
}

fn global_cache_unlimited(db: &ProjectDb) -> bool {
    db.path()
        .ancestors()
        .nth(3)
        .and_then(|home| fs::read_to_string(home.join("config.toml")).ok())
        .and_then(|text| toml::from_str::<layr_core::GlobalConfig>(&text).ok())
        .is_some_and(|cfg| cfg.defaults.cache_limit_gb == 0)
}

fn effective_action_cache_budget(db: &ProjectDb, cwd: &Path, override_bytes: Option<u64>) -> Option<u64> {
    if let Some(bytes) = override_bytes {
        return (bytes > 0).then_some(bytes);
    }
    let mb =
        load_action_cache_cfg(db, cwd).max_mb.or_else(|| (!global_cache_unlimited(db)).then_some(DEFAULT_ACTION_CACHE_MAX_MB))?;
    (mb > 0).then(|| mb.saturating_mul(1024 * 1024))
}

fn action_row_bytes(db: &ProjectDb, key: &str) -> u64 {
    db.query_opt("SELECT bytes FROM action_cache WHERE key = ?1", [key], |r| r.get::<_, i64>(0))
        .ok()
        .flatten()
        .unwrap_or(0)
        .max(0) as u64
}

fn prune_action_budget(db: &ProjectDb, cap: Option<u64>, items: &[(&str, u64)]) {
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

#[cfg_attr(test, derive(Debug))]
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
    isysroot: Option<PathBuf>,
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
    fn trace_eligible(&self) -> bool {
        self.direct_allowed && clang::supported(&self.canonical_args)
    }

    fn allows_direct_mode(&self) -> bool {
        self.response_files.is_empty() && self.trace_eligible()
    }
}

struct PreprocessResult {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    depfile: String,
    dependencies: Vec<String>,
}

fn version_is_clang(version: &str) -> bool {
    version.split_once('\0').is_some_and(|(_, v)| v.to_ascii_lowercase().contains("clang"))
}

fn read_source_snapshot(path: &Path) -> Result<(Vec<u8>, blake3::Hash, FileStatKey)> {
    let mut file = fs::File::open(path)?;
    let stat1 = FileStatKey::of(&file.metadata()?);
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    let stat2 = FileStatKey::of(&file.metadata()?);
    if stat1 != stat2 {
        bail!("source changed during read: {}", path.display());
    }
    let hash = blake3::hash(&bytes);
    Ok((bytes, hash, stat1))
}

fn stat_newer_than(stat: &FileStatKey, started: SystemTime) -> bool {
    let Ok(dur) = started.duration_since(UNIX_EPOCH) else { return true };
    let mark = (dur.as_secs() as i64, dur.subsec_nanos() as i64);
    (stat.mtime_secs, stat.mtime_nanos as i64) > mark || (stat.ctime_secs, stat.ctime_nanos) > mark
}

fn for_each_define_arg(args: &[String], mut f: impl FnMut(&str) -> bool) -> bool {
    let mut prev_d = false;
    for a in args {
        let val = if std::mem::replace(&mut prev_d, a == "-D") { Some(a.as_str()) } else { a.strip_prefix("-D") };
        if val.is_some_and(&mut f) {
            return true;
        }
    }
    false
}

fn arg_has_wdate_time(args: &[String]) -> bool {
    for_each_define_arg(args, |v| v.contains("Wdate-time"))
}

fn gcc_defines_safe(args: &[String]) -> bool {
    !for_each_define_arg(args, |v| ["__has_include", "__has_embed", "??", "##", "%:", "\0"].iter().any(|p| v.contains(p)))
}

fn strip_warning_overrides(args: &[String]) -> impl Iterator<Item = &str> {
    args.iter().map(String::as_str).filter(|&a| !matches!(a, "-w" | "-Wno-date-time" | "-Werror") && !a.starts_with("-Werror="))
}

fn run_clang_rewrite_includes(compiler: &str, parsed: &ParsedCompile, ctx: &ActionExecCtx) -> Result<Vec<u8>, clang::TraceErr> {
    let mut cmd = user_exec_cmd(compiler);
    cmd.current_dir(&ctx.cwd).args(["-E", "-frewrite-includes"]);
    ActionExecCtx::apply_env(&mut cmd, &ctx.env);
    cmd.args(strip_warning_overrides(&parsed.preprocess_args));
    cmd.arg("-Wno-everything");
    let out = cmd.output().map_err(|_| clang::TraceErr::Retryable)?;
    if !out.status.success() {
        return Err(clang::TraceErr::Uncacheable);
    }
    Ok(out.stdout)
}

fn trace_from_pp(
    parsed: &ParsedCompile,
    pp: &PreprocessResult,
    ctx: &ActionExecCtx,
    prep_started: SystemTime,
) -> Result<clang::TraceState, clang::TraceErr> {
    let content_paths: Vec<PathBuf> = parsed
        .content_paths
        .iter()
        .filter_map(|flag| file_flag(CONTENT_FLAGS, flag).map(|(_, raw)| resolve_under(&ctx.cwd, Path::new(raw))))
        .collect();
    let sdk = ctx.env.get("SDKROOT").map(String::as_str);
    clang::trace(
        &ctx.cwd,
        &parsed.input_file,
        &pp.dependencies,
        &pp.stdout,
        &pp.stderr,
        sdk,
        parsed.isysroot.as_deref(),
        &content_paths,
        Some(prep_started),
    )
}

#[allow(clippy::too_many_arguments)]
fn prepare_direct_search(
    compiler: &str,
    parsed: &ParsedCompile,
    pp: &PreprocessResult,
    ctx: &ActionExecCtx,
    source_flags: HeaderFlags,
    any_sentinel: bool,
    all_gcc_safe: bool,
    prep_started: SystemTime,
    clang_pp: bool,
) -> DirectPrep {
    use clang::TraceErr::*;
    let mut trace = match trace_from_pp(parsed, pp, ctx, prep_started) {
        Ok(t) => t,
        Err(Retryable) => return DirectPrep::Retryable,
        Err(Uncacheable) => return DirectPrep::Uncacheable(None),
    };
    if clang_pp {
        if source_flags.has_rewrite_sentinel || any_sentinel {
            return DirectPrep::Uncacheable(Some(Box::new(trace.into_search())));
        }
        let Ok(dd_stdout) = std::str::from_utf8(&pp.stdout) else {
            return DirectPrep::Uncacheable(Some(Box::new(trace.into_search())));
        };
        let rw_stdout = match run_clang_rewrite_includes(compiler, parsed, ctx) {
            Ok(bytes) => bytes,
            Err(Retryable) => return DirectPrep::Retryable,
            Err(Uncacheable) => return DirectPrep::Uncacheable(Some(Box::new(trace.into_search()))),
        };
        let (found, scan_ok) = probes::scan_clang_rewrite(&ctx.cwd, dd_stdout, &rw_stdout);
        let mut probe_uncacheable = !scan_ok;
        for probe in &found {
            match trace.record_probe(probe) {
                Ok(()) => {}
                Err(Retryable) => return DirectPrep::Retryable,
                Err(Uncacheable) => probe_uncacheable = true,
            }
        }
        if probe_uncacheable {
            return DirectPrep::Uncacheable(Some(Box::new(trace.into_search())));
        }
    } else if !source_flags.gcc_raw_safe || !all_gcc_safe || !gcc_defines_safe(&parsed.canonical_args) {
        return DirectPrep::Uncacheable(Some(Box::new(trace.into_search())));
    }
    match trace.finish() {
        Ok(search) if search.unchanged() => DirectPrep::Ready(Box::new(search)),
        Ok(_) | Err(Retryable) => DirectPrep::Retryable,
        Err(Uncacheable) => DirectPrep::Uncacheable(None),
    }
}

enum BuildOutcome {
    Ready(Box<PreparedCompileMiss>),
    TimeMacro,
    Unreadable,
}

impl PreparedCompileMiss {
    /// Captures header digests, stat keys, and the resolved Direct Mode search trace at lookup
    /// time so post-compile verification rejects any header or probe mutation during compilation.
    #[allow(clippy::too_many_arguments)]
    fn build(
        compiler: &str,
        parsed: ParsedCompile,
        pp: PreprocessResult,
        ctx: &ActionExecCtx,
        version: &str,
        direct_key: String,
        source_hash: &blake3::Hash,
        source_stat: FileStatKey,
        source_flags: HeaderFlags,
        prep_started: SystemTime,
        eligible: bool,
        clang_pp: bool,
    ) -> BuildOutcome {
        let scan = match compute_action_key(version, &parsed, &pp, source_hash, &source_stat, prep_started, ctx) {
            ActionKeyOutcome::Ok(s) => s,
            ActionKeyOutcome::TimeMacro => return BuildOutcome::TimeMacro,
            ActionKeyOutcome::Unreadable => return BuildOutcome::Unreadable,
        };
        let direct_prep = if scan.prep_tainted {
            DirectPrep::Retryable
        } else if !eligible {
            if parsed.trace_eligible() {
                match trace_from_pp(&parsed, &pp, ctx, prep_started) {
                    Ok(t) => DirectPrep::Disabled(Some(Box::new(t.into_search()))),
                    Err(clang::TraceErr::Retryable) => DirectPrep::Retryable,
                    Err(clang::TraceErr::Uncacheable) => DirectPrep::Disabled(None),
                }
            } else {
                DirectPrep::Disabled(None)
            }
        } else if is_direct_uncacheable(&direct_key, &scan.action_key) {
            match trace_from_pp(&parsed, &pp, ctx, prep_started) {
                Ok(t) => DirectPrep::Uncacheable(Some(Box::new(t.into_search()))),
                Err(clang::TraceErr::Retryable) => DirectPrep::Retryable,
                Err(clang::TraceErr::Uncacheable) => DirectPrep::Uncacheable(None),
            }
        } else {
            prepare_direct_search(
                compiler,
                &parsed,
                &pp,
                ctx,
                source_flags,
                scan.any_sentinel,
                scan.all_gcc_safe,
                prep_started,
                clang_pp,
            )
        };
        BuildOutcome::Ready(Box::new(Self {
            response_files: parsed.response_files,
            action_key: scan.action_key,
            direct_key,
            cwd: ctx.cwd.clone(),
            input_file: parsed.input_file,
            output_file: parsed.output_file,
            source_hash: source_hash.to_hex().to_string(),
            source_stat: Some(source_stat),
            headers: scan.headers,
            header_stats: scan.header_stats,
            direct_prep,
            depfile: parsed.dep_file.is_some().then_some(pp.depfile),
            plugin_inputs: parsed
                .plugin_args
                .into_iter()
                .filter(|(flag, val, _)| flag != "-add-plugin" && !val.is_empty())
                .map(|(_, val, files)| (val, files))
                .collect(),
            action_cache_max_bytes: ctx.action_cache_max_bytes,
        }))
    }
}

fn bin_stem_lower(tok: &str) -> String {
    let base = Path::new(tok).file_name().and_then(|s| s.to_str()).unwrap_or("").to_ascii_lowercase();
    base.strip_suffix(".exe").unwrap_or(&base).to_string()
}

fn is_supported_cc_binary(compiler: &str) -> bool {
    let base = bin_stem_lower(compiler);
    matches!(base.as_str(), "clang" | "clang++" | "cc" | "c++" | "gcc" | "g++")
        || ["clang-", "clang++-", "gcc-", "g++-"].iter().any(|p| base.starts_with(p))
}

fn source_ext_is_cpp(path: &Path) -> Option<bool> {
    match path.extension()?.to_str()? {
        "cc" | "cpp" | "cxx" | "C" | "mm" | "ii" => Some(true),
        "c" | "m" | "i" => Some(false),
        _ => None,
    }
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

fn observe_plugin_value(db: &ProjectDb, cwd: &Path, next: &str, val: &str) -> Result<Vec<(usize, String)>, String> {
    let mut files = Vec::new();
    for (offset, cand) in std::iter::once((0, val))
        .chain(val.match_indices('=').map(|(p, _)| (p + 1, &val[p + 1..])))
        .filter(|(_, s)| !s.is_empty())
    {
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
    is_clang: bool,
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
    if !is_clang {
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
    let err = |s: &str| Err(vec![s.into()]);
    let miss_val = |f: &str| Err(vec![format!("flag {f} without a value")]);
    if !is_supported_cc_binary(compiler) {
        return err("not a C/C++ compiler driver");
    }

    let Some((args, response_files)) = ResponseFiles::expand(args, cwd) else { return err("unsupported response file") };
    let is_clang = Path::new(compiler).file_name().and_then(|s| s.to_str()).is_some_and(|b| b.starts_with("clang"));
    let mut obstacles = Vec::new();
    let mut push_obstacle = |r: String| {
        if !obstacles.contains(&r) {
            obstacles.push(r);
        }
    };
    let (mut saw_unknown, mut has_c, mut explicit_compilation_dir, mut has_sys_header_deps, mut has_md) =
        (false, false, false, false, false);
    let (mut direct_allowed, mut g_record, mut f_record) = (true, false, false);
    let (mut output_spelling, mut dep_file, mut input_file, mut isysroot, mut ac_cfg) = (None, None, None, None, None);
    let (mut dep_flags, mut dep_target_flags, mut canonical_args, mut preprocess_args, mut content_paths, mut plugin_args) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new());

    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        let content = file_flag(CONTENT_FLAGS, a);
        let (step, keep) = if let Some((prefix, raw_path)) = content.or_else(|| file_flag(PROFILE_FLAGS, a)) {
            if let Some(digest) = profile_input_digest(db, &resolve_under(cwd, Path::new(raw_path))) {
                canonical_args.push(format!("{prefix}blake3:{digest}"));
                if content.is_some() {
                    preprocess_args.push(a.clone());
                    content_paths.push(a.clone());
                }
            } else {
                push_obstacle(format!("unreadable file in {prefix}"));
            }
            (1, false)
        } else if a == "-c" {
            has_c = true;
            (1, false)
        } else if (output_spelling.is_some() && a.starts_with("-o")) || (dep_file.is_some() && a.starts_with("-MF")) {
            return err("repeated -o or -MF");
        } else if let Some((flag, rest)) = ["-o", "-MF", "-MT", "-MQ"].into_iter().find_map(|f| a.strip_prefix(f).map(|r| (f, r)))
        {
            let (val, step) = if rest.is_empty() {
                let Some(v) = args.get(i + 1) else { return miss_val(a) };
                (v.as_str(), 2)
            } else {
                (rest, 1)
            };
            match flag {
                "-o" => output_spelling = Some(val.to_string()),
                "-MF" => dep_file = Some(PathBuf::from(val)),
                _ => dep_target_flags.extend([flag.to_string(), val.to_string()]),
            }
            (step, false)
        } else if matches!(a.as_str(), "-MD" | "-MMD" | "-MP") {
            if a != "-MP" && std::mem::replace(&mut has_md, true) {
                return err("repeated -MD or -MMD");
            }
            dep_flags.push(a.clone());
            (1, false)
        } else if a.starts_with("-M") {
            saw_unknown = true;
            push_obstacle(unsupported(a));
            (1, false)
        } else if a == "-mllvm" {
            let Some(next) = args.get(i + 1) else { return miss_val(a) };
            let ok = flags::mllvm(next);
            if !ok {
                push_obstacle(unsupported(&format!("-mllvm {next}")));
            }
            (2, ok)
        } else if a == "-Xclang" || a.starts_with("-Xclang=") {
            let Some((next, step)) = xclang_next(&args, i) else {
                return if a == "-Xclang" { miss_val(a) } else { Err(vec![unsupported(a)]) };
            };
            if flags::xclang(next) {
                has_sys_header_deps |= next == "-sys-header-deps";
                (step, true)
            } else if next == "-target-feature" {
                match xclang_next(&args, i + step) {
                    Some((feat, s2)) if xclang_target_feature(feat) => (step + s2, true),
                    Some((feat, s2)) => {
                        push_obstacle(unsupported(&format!("-Xclang {next} -Xclang {feat}")));
                        (step + s2, false)
                    }
                    None => {
                        push_obstacle(unsupported(&format!("-Xclang {next}")));
                        (step, false)
                    }
                }
            } else if next == "-add-plugin" || next.starts_with("-plugin-arg-") {
                let cfg = ac_cfg.get_or_insert_with(|| load_action_cache_cfg(db, cwd));
                let step =
                    match parse_xclang_plugin(db, is_clang, &args, i, next, step, cwd, &cfg.clang_plugins, &mut plugin_args) {
                        Ok(n) => n,
                        Err((r, n)) => {
                            push_obstacle(r);
                            n
                        }
                    };
                (step, false)
            } else {
                push_obstacle(if step == 1 { unsupported(a) } else { unsupported(&format!("-Xclang {next}")) });
                (step, false)
            }
        } else if let Some(rest) = a.strip_prefix("-x") {
            let (lang, step) = if rest.is_empty() {
                let Some(v) = args.get(i + 1) else { return miss_val(a) };
                (v.as_str(), 2)
            } else {
                (rest, 1)
            };
            let ok = supported_language(lang);
            if !ok {
                push_obstacle(if step == 1 { unsupported(a) } else { unsupported(&format!("-x {lang}")) });
            }
            (step, ok)
        } else if flag_takes_separate_arg(a) {
            let Some(next) = args.get(i + 1) else { return miss_val(a) };
            if matches!(a.as_str(), "-isysroot" | "--sysroot") {
                isysroot = Some(resolve_under(cwd, Path::new(next)));
            }
            (2, true)
        } else if !a.starts_with('-') {
            // A language switch such as -x only affects subsequent inputs, so the source keeps its position.
            if input_file.replace(PathBuf::from(a)).is_some() && !saw_unknown {
                return err("more than one input file");
            }
            (1, true)
        } else if let Some(("-fdebug-compilation-dir" | "-ffile-compilation-dir", dir)) = a.split_once('=') {
            explicit_compilation_dir = !dir.is_empty();
            (1, true)
        } else if a.strip_prefix("--gcc-toolchain=").is_some_and(|v| !v.is_empty()) {
            // Clang selects the highest GCC version under this root dynamically, so
            // direct manifests cannot validate new sibling versions; use -E hits only.
            direct_allowed = false;
            (1, true)
        } else if let Some(has_comp_dir) = assembler_flag(a) {
            explicit_compilation_dir |= has_comp_dir;
            canonical_args.push(a.clone());
            (1, false)
        } else if flags::driver(a, is_clang) {
            if let Some(rest) = a.strip_prefix("--sysroot=").filter(|r| !r.is_empty()) {
                isysroot = Some(resolve_under(cwd, Path::new(rest)));
            }
            match a.as_str() {
                "-grecord-command-line" | "-grecord-gcc-switches" => g_record = true,
                "-gno-record-command-line" | "-gno-record-gcc-switches" => g_record = false,
                "-frecord-command-line" | "-frecord-gcc-switches" => f_record = true,
                "-fno-record-command-line" | "-fno-record-gcc-switches" => f_record = false,
                _ => {}
            }
            (1, true)
        } else {
            use flags::AllowVerdict::*;
            let cfg = ac_cfg.get_or_insert_with(|| load_action_cache_cfg(db, cwd));
            let verdict = flags::check_user_allowed(a, &cfg.allow_flags);
            let ok = verdict == Admitted;
            if !ok {
                saw_unknown = true;
                push_obstacle(if verdict == DeniedHazard {
                    format!("denied hazard flag {a} (cannot be admitted via allow_flags)")
                } else {
                    unsupported(a)
                });
            }
            (1, ok)
        };
        if keep {
            canonical_args.extend_from_slice(&args[i..i + step]);
            preprocess_args.extend_from_slice(&args[i..i + step]);
        }
        i += step;
    }

    if !has_c {
        return err("no -c");
    }
    if !obstacles.is_empty() {
        return Err(obstacles);
    }
    let Some(input_file) = input_file else { return err("no input file") };
    if source_ext_is_cpp(&input_file).is_none() {
        let ext = input_file.extension().map(|e| e.to_string_lossy()).unwrap_or_default();
        return Err(vec![format!("input is not a C/C++ source (.{ext})")]);
    }
    if !resolve_under(cwd, &input_file).is_file() {
        return err("input file not found");
    }
    let Some(output_spelling) = output_spelling else { return err("no -o") };
    let output_file = PathBuf::from(&output_spelling);
    if !has_md && (dep_file.is_some() || !dep_flags.is_empty() || !dep_target_flags.is_empty()) {
        return err("dependency flags without -MD or -MMD");
    }
    if output_file == Path::new("-") || dep_file.as_deref() == Some(Path::new("-")) {
        return err("output to stdout");
    }
    if has_md {
        dep_file.get_or_insert_with(|| output_file.with_extension("d"));
    }
    if dep_file.as_ref().is_some_and(|p| resolve_under(cwd, p) == resolve_under(cwd, &output_file)) {
        return err("depfile is the object file");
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
        isysroot,
        content_paths,
        plugin_args,
        canonical_args,
        preprocess_args,
    })
}

fn run_preprocessor(
    compiler: &str,
    parsed: &ParsedCompile,
    ctx: &ActionExecCtx,
    trace: bool,
    clang_pp: bool,
) -> Option<PreprocessResult> {
    // Preserve the caller's exact -MMD output, but always use the full list
    // (including system headers) to identify a compilation. When Clang runs
    // with `-Xclang -sys-header-deps`, its `-MMD` output already includes
    // system headers, so a second `-E -M` invocation is unnecessary.
    let filtered = parsed.dep_flags.iter().any(|f| f == "-MMD");
    let mode = if filtered { "-MMD" } else { "-MD" };
    let (out, depfile) = preprocess(compiler, parsed, ctx, mode, trace, true, clang_pp)?;
    let dependencies = if filtered && !(parsed.is_clang && parsed.has_sys_header_deps) {
        parse_makefile_deps(&preprocess(compiler, parsed, ctx, "-M", false, false, clang_pp)?.1)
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
    detect_time: bool,
    clang_pp: bool,
) -> Option<(std::process::Output, String)> {
    let mut cmd = user_exec_cmd(compiler);
    cmd.current_dir(&ctx.cwd).arg("-E");
    ActionExecCtx::apply_env(&mut cmd, &ctx.env);
    if trace {
        cmd.args(clang::TRACE_FLAGS);
        if clang_pp {
            cmd.arg("-dD");
        }
    }
    if detect_time {
        cmd.args(strip_warning_overrides(&parsed.preprocess_args));
        if clang_pp {
            cmd.arg("-Wno-everything");
        }
        cmd.args(["-Wdate-time", "-Wno-error=date-time", "-Wsystem-headers", "-fdiagnostics-show-option"]);
    } else {
        cmd.args(&parsed.preprocess_args);
    }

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

fn hash_strs<'a>(h: &mut blake3::Hasher, items: impl IntoIterator<Item = &'a String>) {
    for s in items {
        hash_terminated(h, s.as_bytes());
    }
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
        hash_strs(&mut hasher, recorded);
    }
    hash_strs(&mut hasher, &parsed.canonical_args);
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

struct ActionKeyScan {
    action_key: String,
    headers: Vec<(String, String)>,
    header_stats: Vec<FileStatKey>,
    prep_tainted: bool,
    any_sentinel: bool,
    all_gcc_safe: bool,
}

enum ActionKeyOutcome {
    Ok(ActionKeyScan),
    TimeMacro,
    Unreadable,
}

fn compute_action_key(
    version: &str,
    parsed: &ParsedCompile,
    pp: &PreprocessResult,
    source_hash: &blake3::Hash,
    source_stat: &FileStatKey,
    prep_started: SystemTime,
    ctx: &ActionExecCtx,
) -> ActionKeyOutcome {
    let mut hasher = compile_key(b"layr-cc-v4\0", version, parsed, ctx, !parsed.explicit_compilation_dir);
    hash_sized(&mut hasher, &pp.stdout);

    // -E can discard columns used by debug info and __builtin_COLUMN().
    // Include bytes from every input, even when the token stream is identical.
    let input = clang::normalize_lexical(&resolve_under(&ctx.cwd, &parsed.input_file));
    let mut found = false;
    let mut headers: BTreeMap<String, (String, FileStatKey)> = BTreeMap::new();
    let (mut prep_tainted, mut any_sentinel, mut all_gcc_safe) = (false, false, true);
    for dep in &pp.dependencies {
        let path = clang::normalize_lexical(&resolve_under(&ctx.cwd, Path::new(dep)));
        if path == input {
            found = true;
            hasher.update(source_hash.as_bytes());
        } else {
            let Ok((hex, stat, flags)) = hash_and_scan_file_cached(&path) else {
                return ActionKeyOutcome::Unreadable;
            };
            if flags.has_wdate_time {
                return ActionKeyOutcome::TimeMacro;
            }
            prep_tainted |= stat_newer_than(&stat, prep_started);
            any_sentinel |= flags.has_rewrite_sentinel;
            all_gcc_safe &= flags.gcc_raw_safe;
            hasher.update(hex.as_bytes());
            let key = path.to_string_lossy().into_owned();
            if let Some((prev, _)) = headers.insert(key, (hex.clone(), stat))
                && prev != hex
            {
                return ActionKeyOutcome::Unreadable;
            }
        }
    }
    if !found {
        return ActionKeyOutcome::Unreadable;
    }
    let src_now = stat_and_hash_file(&input);
    if !src_now.is_ok_and(|(h, s)| h == source_hash.to_hex().as_str() && s == *source_stat) {
        prep_tainted = true;
    }
    let (header_pairs, header_stats): (Vec<_>, Vec<_>) =
        headers.into_iter().map(|(path, (hex, stat))| ((path, hex), stat)).unzip();
    ActionKeyOutcome::Ok(ActionKeyScan {
        action_key: format!("cc:{}", hex::encode(hasher.finalize().as_bytes())),
        headers: header_pairs,
        header_stats,
        prep_tainted,
        any_sentinel,
        all_gcc_safe,
    })
}

fn compute_direct_key(version: &str, parsed: &ParsedCompile, source_hash: &blake3::Hash, ctx: &ActionExecCtx) -> String {
    // Clang-native direct manifest format (invalidates pre-refactor manifests).
    let mut hasher = compile_key(b"layr-cc-direct-v9\0", version, parsed, ctx, true);
    // Direct hits replay the exact depfile. Object reuse across other target names
    // remains possible through the preprocessed key.
    hasher.update(b"\0deps\0");
    hash_strs(&mut hasher, parsed.dep_flags.iter().chain(&parsed.dep_target_flags));
    if parsed.dep_file.is_some() && parsed.dep_target_flags.is_empty() {
        hash_terminated(&mut hasher, parsed.output_spelling.as_bytes());
    }
    // Empty for every command that was cacheable before, so those keys stay the same.
    if !parsed.content_paths.is_empty() {
        hasher.update(b"\0content-paths\0");
        hash_strs(&mut hasher, &parsed.content_paths);
    }
    hasher.update(source_hash.as_bytes());
    format!("dm:{}", hex::encode(hasher.finalize().as_bytes()))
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

const DIRECT_UNCACHEABLE_MAX: usize = 16_384;
static DIRECT_UNCACHEABLE: OnceLock<Mutex<HashSet<(String, String)>>> = OnceLock::new();

enum DirectStoreOutcome {
    Stored(u64),
    Uncacheable,
    Retryable,
}

fn store_direct_bytes(pool: &ObjectPool, db: &ProjectDb, prepared: &PreparedCompileMiss, cap: Option<u64>) -> u64 {
    if let Ok(DirectStoreOutcome::Stored(n)) = store_direct_manifest(pool, db, prepared, cap) { n } else { 0 }
}

fn store_cc_object(
    pool: &ObjectPool,
    db: &ProjectDb,
    key: &str,
    obj_bytes: &[u8],
    cap: Option<u64>,
) -> Result<(bool, ObjectId, Vec<u8>)> {
    let payload = encode_artifact(obj_bytes);
    let len = payload.len() as u64;
    if cap.is_some_and(|c| len > c) {
        prune_action_budget(db, cap, &[]);
        return Ok((false, ObjectPool::blob_object_id(&payload)?, payload));
    }
    let oid = pool.put_blob(&payload)?;
    upsert_action_row(db, key, &oid, len as i64)?;
    Ok((true, oid, payload))
}

fn direct_uncacheable_lock() -> std::sync::MutexGuard<'static, HashSet<(String, String)>> {
    DIRECT_UNCACHEABLE.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner())
}

fn is_direct_uncacheable(direct_key: &str, action_key: &str) -> bool {
    direct_uncacheable_lock().contains(&(direct_key.to_owned(), action_key.to_owned()))
}

fn mark_direct_uncacheable(direct_key: &str, action_key: &str) -> DirectStoreOutcome {
    let mut guard = direct_uncacheable_lock();
    if guard.len() >= DIRECT_UNCACHEABLE_MAX {
        guard.clear();
    }
    guard.insert((direct_key.to_owned(), action_key.to_owned()));
    DirectStoreOutcome::Uncacheable
}

fn headers_unchanged(headers: &[(String, String)]) -> bool {
    headers.iter().all(|(path, want)| stat_and_hash_file(Path::new(path)).is_ok_and(|(got, _)| got == *want))
}

fn inputs_unchanged(prepared: &PreparedCompileMiss) -> bool {
    let abs_input = resolve_under(&prepared.cwd, &prepared.input_file);
    let src_ok = prepared.source_hash.is_empty()
        || stat_and_hash_file(&abs_input).is_ok_and(|(hash, stat)| {
            hash == prepared.source_hash && prepared.source_stat.as_ref().is_none_or(|want| *want == stat)
        });
    let headers_ok = prepared.headers.iter().enumerate().all(|(i, (path, want_hash))| {
        stat_and_hash_file(Path::new(path)).is_ok_and(|(got_hash, got_stat)| {
            got_hash == *want_hash && prepared.header_stats.get(i).is_none_or(|want_stat| *want_stat == got_stat)
        })
    });
    let search_ok = match &prepared.direct_prep {
        DirectPrep::Ready(search) => search.unchanged(),
        DirectPrep::Uncacheable(Some(w)) | DirectPrep::Disabled(Some(w)) => w.unchanged(),
        DirectPrep::Uncacheable(None) | DirectPrep::Disabled(None) => true,
        DirectPrep::Retryable => false,
    };
    src_ok && headers_ok && search_ok
}

fn store_direct_manifest(
    pool: &ObjectPool,
    db: &ProjectDb,
    prepared: &PreparedCompileMiss,
    cap: Option<u64>,
) -> Result<DirectStoreOutcome> {
    use DirectStoreOutcome::*;
    if !inputs_unchanged(prepared) {
        return Ok(Retryable);
    }
    if is_direct_uncacheable(&prepared.direct_key, &prepared.action_key) {
        return Ok(Uncacheable);
    }
    let search = match &prepared.direct_prep {
        DirectPrep::Uncacheable(_) => return Ok(mark_direct_uncacheable(&prepared.direct_key, &prepared.action_key)),
        DirectPrep::Disabled(_) | DirectPrep::Retryable => return Ok(Retryable),
        DirectPrep::Ready(s) => s,
    };

    let manifest = DirectManifest {
        action_key: prepared.action_key.clone(),
        headers: prepared.headers.clone(),
        search: (**search).clone(),
        depfile: prepared.depfile.clone(),
    };
    let bytes = serde_json::to_vec(&manifest)?;
    if cap.is_some_and(|c| bytes.len() as u64 > c) {
        return Ok(Retryable);
    }
    let oid = pool.put_blob(&bytes)?;
    upsert_action_row(db, &prepared.direct_key, &oid, bytes.len() as i64)?;
    Ok(Stored(bytes.len() as u64))
}

/// The manifest stored under `direct_key`, if every lookup and header it recorded is unchanged.
fn load_valid_manifest(pool: &ObjectPool, db: &ProjectDb, direct_key: &str) -> Result<Option<DirectManifest>> {
    let Some(oid) = lookup_action_oid(db, direct_key)? else { return Ok(None) };
    let Ok(raw) = pool.get_blob(&oid) else { return Ok(None) };
    let Ok(manifest) = serde_json::from_slice::<DirectManifest>(&raw) else { return Ok(None) };
    let valid = manifest.search.unchanged() && headers_unchanged(&manifest.headers);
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
    let Some(manifest) = load_valid_manifest(pool, db, direct_key)? else { return Ok(None) };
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
            restore(obj_bytes, true)?;
            upsert_action_row(db, key, &oid, raw.len() as i64)?;
            let dm_bytes = direct_key.map_or(0, |dk| action_row_bytes(db, dk));
            prune_action_budget(db, cap, &[(key, raw.len() as u64), (direct_key.unwrap_or(""), dm_bytes)]);
        } else {
            restore(obj_bytes, false)?;
            prune_action_budget(db, cap, &[]);
        }
        Ok(())
    })();
    if let Err(err) = store_res {
        ActionCache::record_remote_errors(db, &res.errors);
        return Err(err);
    }
    let _ = bump_counter(db, CounterKind::Hit { direct, remote: Some(&res.errors) });
    Ok(Some(oid))
}

type DigestMap = BTreeMap<String, CachedFileDigest>;

#[derive(Serialize, Deserialize)]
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
    let canon = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let cache_path = db.path().with_file_name(PROFILE_DIGESTS_FILE_NAME);
    let path_key = canon.to_string_lossy().into_owned();
    hash_file_blake3_with_memo(
        &canon,
        |sk| {
            let map: DigestMap = read_json_file(&cache_path);
            map.get(&path_key).filter(|e| e.key == *sk).map(|e| e.blake3.clone())
        },
        |sk, digest| {
            let lock = PROFILE_DIGESTS_LOCK.get_or_init(Default::default);
            if let Ok(_g) = lock.lock() {
                let mut map: DigestMap = read_json_file(&cache_path);
                map.insert(
                    path_key.clone(),
                    CachedFileDigest { key: sk.clone(), blake3: digest.to_owned(), version_output: None },
                );
                write_json_file(&cache_path, &map, "prof");
            }
        },
    )
    .ok()
}

// Compiler version probing & live preprocessor execution
// (File BLAKE3 stat-cached hashing lives in `crate::digest_cache`.)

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
    let stat_key = FileStatKey::of(&file.metadata().ok()?);
    let safe_to_cache = stat_key.settled(now);
    let is_native = is_native_executable_binary(&resolved);

    let cache_path = db.path().with_file_name(COMPILER_DIGESTS_FILE_NAME);
    let path_key = format!("{compiler}\0{}", resolved.display());
    let mut map: DigestMap = read_json_file(&cache_path);

    let cached = safe_to_cache.then(|| map.get(&path_key).filter(|e| e.key == stat_key)).flatten();
    if is_native
        && let Some(entry) = cached
        && let Some(version) = &entry.version_output
    {
        return Some(format!("blake3:{}\n{version}", entry.blake3));
    }
    let known = cached.map(|entry| entry.blake3.clone());
    let mut cmd = user_exec_cmd(compiler);
    cmd.current_dir(cwd).arg("--version");
    ActionExecCtx::apply_env(&mut cmd, env);
    let out = cmd.output().ok().filter(|o| o.status.success())?;
    let combined =
        [&out.stdout, &out.stderr].into_iter().map(|b| String::from_utf8_lossy(b).trim().to_string()).find(|t| !t.is_empty())?;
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

fn apply_remote_errors(c: &mut ActionCacheStats, errors: &RemoteActionErrors) {
    if errors.count > 0 {
        c.remote_errors += errors.count;
        if let Some(r) = &errors.last_error {
            c.last_remote_error = Some(truncate_diagnostic(r, MAX_REMOTE_ERROR_BYTES));
        }
    }
}

fn bump_counter(db: &ProjectDb, kind: CounterKind<'_>) -> Result<()> {
    use CounterKind::*;
    use layr_objects::cost::{Cost, inc};
    match kind {
        Hit { .. } => inc(Cost::ActionHits),
        Miss => inc(Cost::ActionMisses),
        Passthrough(_) => inc(Cost::ActionPassthroughs),
        RemoteError(..) => {}
    }
    update_counters(db, |c| match kind {
        Hit { direct, remote } => {
            c.hits += 1;
            c.direct_hits += u64::from(direct);
            if let Some(errors) = remote {
                c.remote_hits += 1;
                apply_remote_errors(c, errors);
            }
        }
        RemoteError(errors) => apply_remote_errors(c, errors),
        Miss => c.misses += 1,
        Passthrough(reasons) => {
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
fn update_counters(db: &ProjectDb, mutate: impl FnOnce(&mut ActionCacheStats)) -> Result<()> {
    let path = db.path().with_file_name(STATS_FILE_NAME);
    let lock = crate::store::open_lock_rw(&path.with_extension("lock"))?;
    lock.lock()?;
    let mut counters: ActionCacheStats = read_json_file(&path);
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
