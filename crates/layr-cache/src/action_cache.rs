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
mod clang_cl;
mod flags;
pub(crate) mod probes;
pub mod seed;
mod thinlto_bc;
use self::clang_cl::{MsvcStep, PIN_MSVER, PIN_NOSTD, ShowIncludes, is_clang_cl_driver, strip_clang_passthrough};
use crate::{
    cache_common::{
        ResponseFiles, for_each_makefile_prereq, is_native_executable_binary, lookup_action_oid, read_json_file, resolve_under,
        run_passthrough, touch_action_keys, upsert_action_row, write_json_file, write_output_file_atomic,
    },
    digest_cache::{
        HeaderFlags, hash_and_scan_file_cached, hash_file_blake3_with_memo, hash_open_file_blake3, stat_and_hash_file,
    },
};
use CounterKind::*;
use DirectPrep::*;
use anyhow::{Context, Result, bail};
use blake3::{Hash, Hasher};
use clang::{Search, TRACE_FLAGS, TraceErr, TraceState, normalize_lexical, supported, trace};
use layr_core::{ProjectDb, now_unix};
use layr_objects::{
    ObjectId, ObjectPool,
    cost::{Cost, inc},
    fsutil::{FileStatKey, user_exec_cmd},
};
use serde::{Deserialize, Serialize};
use serde_json::{from_slice, to_vec};
use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    env,
    fs::{File, canonicalize, create_dir_all, metadata, read, read_to_string, remove_file},
    io::{ErrorKind, Read, Write},
    iter::once,
    mem::{DropGuard, replace, take},
    path::{Path, PathBuf},
    process::{Command, Output, id},
    str::from_utf8,
    sync::atomic::{AtomicU64, Ordering},
    sync::{Mutex, MutexGuard, OnceLock},
    time::{SystemTime, UNIX_EPOCH},
};

const ARTIFACT_MAGIC: &[u8; 4] = b"LCC2";
const STATS_FILE_NAME: &str = "action_cache_stats.json";
const COMPILER_DIGESTS_FILE_NAME: &str = "compiler_digests.json";
const PROFILE_DIGESTS_FILE_NAME: &str = "profile_digests.json";
const TIME_REASON: &str = "source uses __DATE__, __TIME__ or __TIMESTAMP__";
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

#[cfg(all(test, unix))]
type PersistedCounters = ActionCacheStats;

pub fn env_flag(name: &str) -> bool {
    env::var(name).is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
}

/// Write captured `clang-cl /showIncludes[:user]` lines to stdout.
pub fn emit_show_includes(text: &str) {
    let mut out = std::io::stdout();
    let _ = out.write_all(text.as_bytes()).and_then(|()| out.flush());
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
    search: Search,
    /// The caller's exact dependency output, including targets and -MP phony rules.
    depfile: Option<String>,
    /// Captured `Note: including file:` lines for `clang-cl /showIncludes[:user]`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    show_includes: Option<String>,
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

/// Explicit execution context so `ActionCache` can run safely both in-process and inside
/// a long-lived `layr` daemon serving multiple concurrent `layr-cc` clients from different cwds.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ActionExecCtx {
    pub cwd: PathBuf,
    // A daemon/client pair must agree on capturing the include environment,
    // including development builds with the same package version.
    #[serde(rename = "codegen_env_v3")]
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
    "INCLUDE",
    "EXTERNAL_INCLUDE",
    "LIB",
    "CL",
    "_CL_",
    "VCINSTALLDIR",
    "VCToolsInstallDir",
    "VCToolsVersion",
    "WindowsSdkDir",
    "WindowsSDKVersion",
    "UniversalCRTSdkDir",
    "UCRTVersion",
];

const CLANG_CL_ONLY_ENV_VARS: &[&str] = CODEGEN_ENV_VARS.split_at(14).1;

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
    Ready(Box<Search>),
    Uncacheable(Option<Box<Search>>),
    Disabled,
    #[default]
    Retryable,
}

/// Metadata captured on a cache miss so the client can invoke the real compiler locally
/// (preserving process group, stdio, and signals) and then hand the compiled `.o` back to store.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct PreparedCompileMiss {
    response_files: ResponseFiles,
    pub action_key: String,
    pub direct_key: String,
    pub cwd: PathBuf,
    pub input_file: PathBuf,
    pub output_file: PathBuf,
    pub source_hash: String,
    source_stat: Option<FileStatKey>,
    headers: Vec<(String, String)>,
    header_stats: Vec<FileStatKey>,
    direct_prep: DirectPrep,
    dep_file: Option<PathBuf>,
    depfile: Option<String>,
    #[serde(default)]
    profile_inputs: Vec<(PathBuf, String)>,
    #[serde(default)]
    profile_stats: Vec<FileStatKey>,
    #[serde(default)]
    profile_link_stats: Vec<Vec<FileStatKey>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    show_includes: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    plugin_inputs: Vec<(String, Vec<(usize, String)>)>,
    action_cache_max_bytes: Option<u64>,
}

#[derive(Clone, Debug)]
pub enum ActionLookupOutcome {
    Hit {
        key: String,
        object_id: ObjectId,
        /// `Note: including file:` lines to replay on stdout for `clang-cl /showIncludes[:user]`.
        show_includes: Option<String>,
    },
    Miss(Box<PreparedCompileMiss>),
    /// The command runs uncached. `reason` names the first obstacle, such as an unsupported flag.
    Passthrough {
        reason: String,
    },
}

fn passthrough(db: &ProjectDb, reasons: Vec<String>) -> Result<ActionLookupOutcome> {
    let _ = bump_counter(db, Passthrough(&reasons));
    Ok(ActionLookupOutcome::Passthrough { reason: reasons.join("; ") })
}

/// Optional C/C++ compiler action cache backed by `ObjectPool` + `meta.sqlite` `action_cache`.
pub struct ActionCache;

impl ActionCache {
    /// Multicall entry point: execute a compiler command with transparent C/C++ `.o` caching.
    /// Returns the process exit code (0 on cache hit or successful compile).
    #[cfg(all(test, unix))]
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
    #[cfg(all(test, unix))]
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
        use ActionLookupOutcome::*;
        if args.is_empty() {
            bail!("empty compiler invocation");
        }
        let compiler = &args[0];
        let compiler_args = &args[1..];

        let parsed = match parse_cacheable_compile(db, compiler, compiler_args, &ctx.cwd) {
            Ok(parsed) => parsed,
            Err(reasons) => return passthrough(db, reasons),
        };
        if let Some(idx_rel) = parsed.thinlto_index.clone() {
            return lookup_thinlto(pool, db, compiler, &parsed, &idx_rel, ctx, remote);
        }

        let pass = |r: &str| passthrough(db, vec![r.into()]);
        let prep = match CompilePrep::init(compiler, &parsed, ctx, ctx.disable_direct, || {
            compiler_version_fingerprint(db, compiler, &ctx.cwd, &ctx.env)
        })? {
            Ok(p) => p,
            Err(r) => return pass(r),
        };
        if prep.direct
            && let Some((key, object_id, show_includes)) = try_direct_mode_hit(pool, db, &parsed, &prep.direct_key, ctx, remote)?
        {
            return Ok(Hit { key, object_id, show_includes });
        }

        let (dep_file, clang_pp) = (parsed.dep_file.clone(), prep.clang_pp);
        let prepared = match PreparedCompileMiss::prepare(compiler, &parsed, ctx, prep, |_| true) {
            PrepOutcome::Ready(p) => p,
            PrepOutcome::Passthrough(r) => return pass(r),
            PrepOutcome::Stale => return pass("dependency list unreadable"),
        };
        let key = prepared.action_key.clone();
        let cap = effective_action_cache_budget(db, &ctx.cwd, ctx.action_cache_max_bytes);
        let restore = |obj_bytes: &[u8], store_local: bool| -> Result<()> {
            let owned_dep = (dep_file.is_some() && prepared.depfile.is_none())
                .then(|| {
                    resolve_mmd_dep(compiler, &parsed, ctx, &prepared.headers, clang_pp).context("generate valid -MMD depfile")
                })
                .transpose()?;
            let dep_txt = prepared.depfile.as_deref().or(owned_dep.as_deref());
            restore_cc_outputs(&ctx.cwd, dep_file.as_deref(), dep_txt, &prepared.output_file, obj_bytes)?;
            if store_local {
                let mlen = store_direct_bytes(pool, db, &prepared, dep_txt, cap, false);
                if mlen > 0 {
                    prune_action_budget(
                        db,
                        cap,
                        &[(&prepared.action_key, encode_artifact(obj_bytes).len() as u64), (&prepared.direct_key, mlen)],
                    );
                }
            }
            Ok(())
        };

        if !matches!(prepared.direct_prep, DirectPrep::Retryable)
            && let Some(object_id) = lookup_or_fetch_artifact(pool, db, remote, ctx, &key, None, &restore)?
        {
            return Ok(Hit { key, object_id, show_includes: prepared.show_includes });
        }

        Ok(Miss(prepared))
    }

    /// Phase 2 (daemon-safe): store the compiled `.o` locally + record Direct Mode manifest.
    /// Returns `Some((key, oid, payload))` for the caller/daemon to push to remote peers.
    pub fn store_prepared(
        pool: &ObjectPool,
        db: &ProjectDb,
        prepared: &PreparedCompileMiss,
    ) -> Result<Option<(String, ObjectId, Vec<u8>)>> {
        let _ = bump_counter(db, Miss);
        if !prepared.response_files.unchanged()
            || !profile_inputs_unchanged(db, prepared)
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
        let got_dep = if let Some(df_path) = &prepared.dep_file {
            let Ok(text) = read_to_string(resolve_under(&prepared.cwd, df_path)) else {
                return Ok(None);
            };
            let ok = match &prepared.depfile {
                Some(want) => dep_path_set(&prepared.cwd, &text) == dep_path_set(&prepared.cwd, want),
                None => dep_subset_valid(&prepared.cwd, &prepared.input_file, &prepared.headers, &text),
            };
            if !ok {
                return Ok(None);
            }
            Some(text)
        } else {
            None
        };
        let obj_bytes = read(&abs_output).with_context(|| format!("read compiled object {}", abs_output.display()))?;
        if prepared.action_key.starts_with("tlto:") && !is_valid_object_bytes(&obj_bytes) {
            return Ok(None);
        }
        let cap = effective_action_cache_budget(db, &prepared.cwd, prepared.action_cache_max_bytes);
        let (local, oid, payload) = store_cc_object(pool, db, &prepared.action_key, &obj_bytes, cap)?;
        if local {
            let manifest_dep = prepared.depfile.as_deref().or(got_dep.as_deref());
            let manifest_len = store_direct_bytes(pool, db, prepared, manifest_dep, cap, true);
            prune_action_budget(db, cap, &[(&prepared.action_key, payload.len() as u64), (&prepared.direct_key, manifest_len)]);
        }
        Ok(Some((prepared.action_key.clone(), oid, payload)))
    }

    /// Record attempted remote RPC failures and their most recent concise reason.
    pub fn record_remote_errors(db: &ProjectDb, errors: &RemoteActionErrors) {
        if errors.count > 0 {
            let _ = bump_counter(db, RemoteError(errors));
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

        use ActionExecOutcome as E;
        use ActionLookupOutcome as L;
        match Self::lookup_in_ctx(pool, db, args, &ctx, remote)? {
            L::Hit { key, object_id, show_includes } => {
                if let Some(text) = show_includes {
                    emit_show_includes(&text);
                }
                Ok(E::Hit { key, object_id })
            }
            L::Passthrough { reason } => {
                explain_passthrough(&reason);
                Ok(E::Passthrough { exit_code: run_passthrough(compiler, compiler_args)? })
            }
            L::Miss(prepared) => {
                let exit_code = run_passthrough(compiler, compiler_args)?;
                let stored = if exit_code == 0 {
                    Self::store_prepared(pool, db, &prepared).ok().flatten()
                } else {
                    let _ = bump_counter(db, Miss);
                    None
                };
                let Some((key, object_id, payload)) = stored else {
                    return Ok(E::Miss { key: prepared.action_key, object_id: ObjectId::ZERO, exit_code });
                };
                if let Some(rem) = remote {
                    Self::record_remote_errors(db, &rem.put_action(&key, &object_id, &payload));
                }
                Ok(E::Miss { key, object_id, exit_code })
            }
        }
    }

    /// Read compiler action cache hit/miss/passthrough counters and stored entry totals.
    pub fn stats(db: &ProjectDb) -> Result<ActionCacheStats> {
        let mut s: ActionCacheStats = read_json_file(&db.path().with_file_name(STATS_FILE_NAME));
        (s.stored_entries, s.stored_bytes) = db.read(|conn| {
            Ok(conn.query_row(
                "SELECT COUNT(*), COALESCE(SUM(bytes), 0) FROM action_cache WHERE key LIKE 'cc:%' OR key LIKE 'tlto:%'",
                [],
                |r| Ok((r.get::<_, i64>(0)?.max(0) as usize, r.get::<_, i64>(1)?.max(0) as u64)),
            )?)
        })?;
        s.last_remote_error = s.last_remote_error.as_deref().map(|e| truncate_diagnostic(e, MAX_REMOTE_ERROR_BYTES));
        Ok(s)
    }

    /// Reset hit/miss/passthrough counters and remote error diagnostics to zero.
    pub fn zero_stats(db: &ProjectDb) -> Result<()> {
        update_counters(db, |c| *c = ActionCacheStats::default())
    }
}

pub(super) fn env_action_cache_max_bytes() -> Option<u64> {
    env::var(ACTION_CACHE_MAX_BYTES_ENV).ok().and_then(|raw| raw.trim().parse::<u64>().ok())
}

fn load_action_cache_cfg(db: &ProjectDb, cwd: &Path) -> layr_core::config::ActionCacheDecl {
    db.path().parent().map_or_default(|p| layr_core::RepoConfig::load_action_cache(p, cwd))
}

fn global_cache_unlimited(db: &ProjectDb) -> bool {
    db.path()
        .ancestors()
        .nth(3)
        .and_then(|home| read_to_string(home.join("config.toml")).ok())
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
    let (mut keep, mut used) = (vec![], 0u64);
    for &(key, bytes) in items {
        if bytes > 0 && used.saturating_add(bytes) <= cap {
            used = used.saturating_add(bytes);
            keep.push(key);
        }
    }
    let target = if cap >= 1024 * 1024 { cap - cap / 10 } else { cap };
    let _ = db.prune_action_cache_to_bytes_keeping(cap, target, &keep);
}

#[cfg(all(test, unix))]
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
pub(super) struct ParsedCompile {
    response_files: ResponseFiles,
    input_file: PathBuf,
    output_file: PathBuf,
    output_spelling: String,
    dep_file: Option<PathBuf>,
    dep_flags: Vec<String>,
    dep_target_flags: Vec<String>,
    explicit_compilation_dir: bool,
    effective_relative_file_cd: bool,
    is_clang: bool,
    is_clang_cl: bool,
    show_includes: Option<ShowIncludes>,
    key_output_spelling: bool,
    key_abs_output_path: bool,
    msvc_pins: u8,
    has_sys_header_deps: bool,
    direct_allowed: bool,
    isysroot: Option<PathBuf>,
    /// Original spellings of content-keyed file flags. The compiler names these
    /// files in the depfile, so a direct hit must match them too.
    content_paths: Vec<String>,
    profile_inputs: Vec<(PathBuf, String)>,
    profile_stats: Vec<FileStatKey>,
    profile_link_stats: Vec<Vec<FileStatKey>>,
    /// Key-only `-Xclang` plugin entries `(flag, raw_value, [(byte_offset, blake3_hex)])`.
    /// Kept out of `canonical_args` so plugin payloads are never parsed as driver options.
    plugin_args: Vec<(String, String, Vec<(usize, String)>)>,
    recorded_args: Option<Vec<String>>,
    canonical_args: Vec<String>,
    preprocess_args: Vec<String>,
    lang_mode: probes::LangMode,
    msvc_target: bool,
    thinlto_index: Option<PathBuf>,
    thinlto_raw_args: Option<Vec<String>>,
}

impl ParsedCompile {
    fn trace_eligible(&self) -> bool {
        self.direct_allowed && supported(&self.canonical_args)
    }

    fn allows_direct_mode(&self) -> bool {
        self.response_files.is_empty() && self.trace_eligible()
    }
}

struct PreprocessResult {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    depfile: Option<String>,
    dependencies: Vec<String>,
}

fn version_is_clang(version: &str) -> bool {
    version.split_once('\0').is_some_and(|(_, v)| v.to_ascii_lowercase().contains("clang"))
}

fn read_source_snapshot(path: &Path) -> Result<(Vec<u8>, Hash, FileStatKey)> {
    let mut file = File::open(path)?;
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

pub(crate) fn sys_ts(t: SystemTime) -> Option<(i64, i64)> {
    let d = t.duration_since(UNIX_EPOCH).ok()?;
    Some((d.as_secs() as i64, d.subsec_nanos() as i64))
}

pub(crate) fn stat_tainted_during_prep(stat: &FileStatKey, started: SystemTime, finished: SystemTime) -> bool {
    let (Some(lo), Some(hi)) = (sys_ts(started), sys_ts(finished)) else { return true };
    let m = (stat.mtime_secs, stat.mtime_nanos as i64);
    let c = (stat.ctime_secs, stat.ctime_nanos);
    (m > lo && m <= hi) || (c > lo && c <= hi)
}

fn is_llvm_bitcode(bytes: &[u8]) -> bool {
    bytes.starts_with(b"BC\xc0\xde") || bytes.starts_with(b"\xde\xc0\x17\x0b")
}

fn is_valid_object_bytes(b: &[u8]) -> bool {
    let coff = b.len() >= 20
        && (b.starts_with(b"\x00\x00\xff\xff")
            || matches!(b[..2], [0x4c, 0x01] | [0x64, 0x86] | [0x64, 0xaa] | [0xc4, 0x01] | [0x41, 0xa6]));
    coff || matches!(
        b.get(..4),
        Some(b"\x7fELF" | b"\xfe\xed\xfa\xce" | b"\xce\xfa\xed\xfe" | b"\xfe\xed\xfa\xcf" | b"\xcf\xfa\xed\xfe" | b"\x00asm")
    )
}

fn thinlto_uses_codeview(compiler: &str, args: &[String], version: Option<&str>) -> bool {
    let stem = bin_stem_lower(compiler);
    if stem == "clang-cl" || stem.starts_with("clang-cl-") {
        return true;
    }
    let (mut target, mut prev_target) = (None, false);
    for a in args {
        if replace(&mut prev_target, matches!(a.as_str(), "-target" | "--target")) {
            target = Some(a.as_str());
            continue;
        }
        if a == "-gcodeview" || a.starts_with("-gcodeview-") {
            return true;
        }
        if let Some(t) = a.strip_prefix("--target=") {
            target = Some(t);
        }
    }
    if prev_target {
        return true;
    }
    let default_target =
        version.and_then(|v| v.lines().find_map(|l| l.trim().strip_prefix("Target:")).map(str::trim).filter(|s| !s.is_empty()));
    let Some(t) = target.or(default_target) else { return true };
    let t = t.to_ascii_lowercase();
    const NON_WIN: &[&str] = &[
        "darwin",
        "macos",
        "macosx",
        "ios",
        "tvos",
        "watchos",
        "xros",
        "visionos",
        "linux",
        "android",
        "freebsd",
        "netbsd",
        "openbsd",
        "dragonfly",
        "solaris",
        "illumos",
        "fuchsia",
        "wasm",
    ];
    const WIN_COFF: &[&str] = &["windows", "win32", "mingw", "cygwin", "uefi", "msvc", "coff"];
    !(NON_WIN.iter().any(|k| t.contains(k)) && !WIN_COFF.iter().any(|k| t.contains(k)))
}

fn lookup_thinlto(
    pool: &ObjectPool,
    db: &ProjectDb,
    compiler: &str,
    parsed: &ParsedCompile,
    idx_rel: &Path,
    ctx: &ActionExecCtx,
    remote: Option<&dyn ActionCacheRemote>,
) -> Result<ActionLookupOutcome> {
    let pass = |r: &str| passthrough(db, vec![r.into()]);
    let Some(v) = compiler_version_fingerprint(db, compiler, &ctx.cwd, &ctx.env) else {
        return pass("compiler --version failed");
    };
    let version = format!("{compiler}\0{v}");
    if !version_is_clang(&version) {
        return pass("ThinLTO requires clang");
    }
    let snap = |p: &Path| {
        let abs = normalize_lexical(&resolve_under(&ctx.cwd, p));
        read_source_snapshot(&abs).ok().map(|(b, h, s)| (abs, b, h, s))
    };
    let Some(primary_spelling) = parsed.input_file.to_str() else { return pass("primary input path invalid") };
    let Some((_, primary, p_hash, p_stat)) = snap(&parsed.input_file) else { return pass("primary input unreadable") };
    if !is_llvm_bitcode(&primary) {
        return pass("primary input is not LLVM bitcode");
    }
    let Some((abs_idx, idx_bytes, i_hash, i_stat)) = snap(idx_rel).filter(|(_, b, _, _)| is_llvm_bitcode(b)) else {
        return pass("ThinLTO index unreadable");
    };
    let Some(module_paths) = thinlto_bc::parse_thinlto_module_paths(&idx_bytes) else {
        return pass("ThinLTO index invalid");
    };
    if !module_paths.iter().any(|p| p == primary_spelling) {
        return pass("primary input not in ThinLTO index");
    }
    let Some(abs_idx_s) = abs_idx.to_str() else { return pass("ThinLTO index path invalid") };
    let (mut headers, mut header_stats) = (vec![(abs_idx_s.to_owned(), i_hash.to_hex().to_string())], vec![i_stat]);
    let imports: BTreeSet<&str> = module_paths.iter().map(String::as_str).filter(|&p| p != primary_spelling).collect();
    let cv = thinlto_uses_codeview(compiler, parsed.thinlto_raw_args.as_deref().unwrap_or(&[]), Some(&v));
    let mut hasher = compile_key(
        b"layr-tlto-v2\0",
        &version,
        parsed,
        ctx,
        !parsed.explicit_compilation_dir || cv,
        cv.then_some(parsed.thinlto_raw_args.as_deref()).flatten(),
    );
    hasher.update(p_hash.as_bytes());
    hasher.update(i_hash.as_bytes());
    hasher.update(&(imports.len() as u64).to_le_bytes());
    for line in imports {
        let Some((abs, imp_bytes, h, s)) = snap(Path::new(line)) else { return pass("ThinLTO imported bitcode unreadable") };
        if !is_llvm_bitcode(&imp_bytes) {
            return pass("ThinLTO imported file is not LLVM bitcode");
        }
        let Some(abs_s) = abs.to_str() else { return pass("ThinLTO imported path invalid") };
        hash_sized(&mut hasher, line.as_bytes());
        hasher.update(h.as_bytes());
        headers.push((abs_s.to_owned(), h.to_hex().to_string()));
        header_stats.push(s);
    }
    let key = format!("tlto:{}", hex::encode(hasher.finalize().as_bytes()));
    let restore = |obj: &[u8], _: bool| restore_cc_outputs(&ctx.cwd, None, None, &parsed.output_file, obj);
    if let Some(object_id) = lookup_or_fetch_artifact(pool, db, remote, ctx, &key, None, &restore)? {
        return Ok(ActionLookupOutcome::Hit { key, object_id, show_includes: None });
    }
    Ok(ActionLookupOutcome::Miss(Box::new(PreparedCompileMiss {
        response_files: parsed.response_files.clone(),
        action_key: key,
        cwd: ctx.cwd.clone(),
        input_file: parsed.input_file.clone(),
        output_file: parsed.output_file.clone(),
        source_hash: p_hash.to_hex().to_string(),
        source_stat: Some(p_stat),
        headers,
        header_stats,
        direct_prep: DirectPrep::Disabled,
        profile_inputs: parsed.profile_inputs.clone(),
        profile_stats: parsed.profile_stats.clone(),
        profile_link_stats: parsed.profile_link_stats.clone(),
        action_cache_max_bytes: ctx.action_cache_max_bytes,
        ..Default::default()
    })))
}

pub(super) fn dep_subset_valid(cwd: &Path, input_file: &Path, headers: &[(String, String)], got_dep: &str) -> bool {
    let got = dep_path_set(cwd, got_dep);
    let input = normalize_lexical(&resolve_under(cwd, input_file));
    let hdrs: HashSet<&Path> = headers.iter().map(|(h, _)| Path::new(h.as_str())).collect();
    got.contains(&input) && got.iter().all(|p| *p == input || hdrs.contains(p.as_path()))
}

pub(super) fn resolve_mmd_dep(
    compiler: &str,
    parsed: &ParsedCompile,
    ctx: &ActionExecCtx,
    headers: &[(String, String)],
    clang_pp: bool,
) -> Option<String> {
    preprocess(compiler, parsed, ctx, "-MMD", false, false, clang_pp)
        .map(|(_, d)| d)
        .filter(|d| dep_subset_valid(&ctx.cwd, &parsed.input_file, headers, d))
}

fn dep_path_set(cwd: &Path, text: &str) -> BTreeSet<PathBuf> {
    parse_makefile_deps(text).into_iter().map(|d| normalize_lexical(&resolve_under(cwd, Path::new(&d)))).collect()
}

fn for_each_define_arg(args: &[String], mut f: impl FnMut(&str) -> bool) -> bool {
    let mut prev_d = false;
    for a in args {
        let tok = strip_clang_passthrough(a).unwrap_or(a);
        let val = if replace(&mut prev_d, tok == "-D" || (strip_clang_passthrough(a).is_none() && a == "/D")) {
            Some(tok)
        } else {
            tok.strip_prefix("-D").or_else(|| strip_clang_passthrough(a).is_none().then(|| a.strip_prefix("/D")).flatten())
        };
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

fn strip_warning_overrides(args: &[String], is_clang_cl: bool) -> impl Iterator<Item = &str> {
    let mut skip_next = false;
    args.iter().map(String::as_str).filter(move |&raw| {
        if take(&mut skip_next) {
            return false;
        }
        let a = strip_clang_passthrough(raw).unwrap_or(raw);
        if a == "--warning-suppression-mappings" {
            skip_next = true;
            return false;
        }
        if is_clang_cl && strip_clang_passthrough(raw).is_none() && matches!(raw, "/w" | "-w" | "/W0" | "-W0" | "/WX" | "-WX") {
            return false;
        }
        !a.starts_with("--warning-suppression-mappings=")
            && !matches!(a, "-w" | "-Wno-date-time" | "-Werror")
            && !a.starts_with("-Werror=")
    })
}

fn split_dd(args: &[String]) -> (&[String], &[String]) {
    args.iter().position(|a| a == "--").map_or((args, &[]), |p| (&args[..p], &args[p..]))
}

fn run_clang_rewrite_includes(compiler: &str, parsed: &ParsedCompile, ctx: &ActionExecCtx) -> Result<Vec<u8>, TraceErr> {
    let pfx = if parsed.is_clang_cl { "/clang:" } else { "" };
    let (pre, post) = split_dd(&parsed.preprocess_args);
    let mut cmd = user_exec_cmd(compiler);
    cmd.current_dir(&ctx.cwd).args([if parsed.is_clang_cl { "/E" } else { "-E" }, &format!("{pfx}-frewrite-includes")]);
    ActionExecCtx::apply_env(&mut cmd, &ctx.env);
    for a in strip_warning_overrides(pre, parsed.is_clang_cl) {
        cmd.arg(a);
    }
    cmd.arg(format!("{pfx}-Wno-everything")).args(post);
    let out = cmd.output().map_err(|_| TraceErr::Retryable)?;
    if !out.status.success() {
        return Err(TraceErr::Uncacheable);
    }
    Ok(out.stdout)
}

fn trace_from_pp(
    parsed: &ParsedCompile,
    pp: &PreprocessResult,
    ctx: &ActionExecCtx,
    prep_started: SystemTime,
) -> Result<TraceState, TraceErr> {
    let content_paths: Vec<_> = parsed
        .content_paths
        .iter()
        .filter_map(|flag| {
            file_flag(CONTENT_FLAGS, strip_clang_passthrough(flag).unwrap_or(flag))
                .map(|(_, raw)| resolve_under(&ctx.cwd, Path::new(raw)))
        })
        .collect();
    let sdk = ctx.env.get("SDKROOT").map(String::as_str);
    trace(
        &ctx.cwd,
        &parsed.input_file,
        &pp.dependencies,
        &pp.stdout,
        &pp.stderr,
        sdk,
        parsed.isysroot.as_deref(),
        &content_paths,
        Some(prep_started),
        parsed.msvc_target,
    )
}

pub(super) struct CompilePrep {
    pub(super) version: String,
    pub(super) direct_key: String,
    pub(super) direct: bool,
    pub(super) clang_pp: bool,
    source_hash: Hash,
    source_stat: FileStatKey,
    source_flags: HeaderFlags,
}

impl CompilePrep {
    pub(super) fn init(
        compiler: &str,
        parsed: &ParsedCompile,
        ctx: &ActionExecCtx,
        disable_direct: bool,
        ver: impl FnOnce() -> Option<String>,
    ) -> Result<Result<Self, &'static str>> {
        let abs_input = resolve_under(&ctx.cwd, &parsed.input_file);
        let (raw_source, source_hash, source_stat) =
            read_source_snapshot(&abs_input).with_context(|| format!("read input source {}", abs_input.display()))?;
        let source_flags = HeaderFlags::scan(&raw_source);
        if source_flags.has_wdate_time || arg_has_wdate_time(&parsed.canonical_args) {
            return Ok(Err(TIME_REASON));
        }
        if parsed.is_clang_cl && ["CL", "_CL_"].iter().any(|v| ctx.env.get(*v).is_some_and(|s| !s.is_empty())) {
            return Ok(Err("CL or _CL_ env var is set"));
        }
        let Some(v) = ver() else { return Ok(Err("compiler --version failed")) };
        let version = format!("{compiler}\0{v}");
        let is_msvc_driver = parsed.is_clang_cl || parsed.msvc_target;
        let direct = !disable_direct
            && parsed.allows_direct_mode()
            && (!is_msvc_driver || clang_cl::direct_pinned(parsed.msvc_pins, &ctx.env));
        let clang_pp = parsed.is_clang || version_is_clang(&version);
        let direct_key = compute_direct_key(&version, parsed, &source_hash, ctx);
        Ok(Ok(Self { version, direct_key, direct, clang_pp, source_hash, source_stat, source_flags }))
    }
}

enum PrepOutcome {
    Ready(Box<PreparedCompileMiss>),
    Stale,
    Passthrough(&'static str),
}

impl PreparedCompileMiss {
    fn prepare(
        compiler: &str,
        parsed: &ParsedCompile,
        ctx: &ActionExecCtx,
        prep: CompilePrep,
        deps_ok: impl FnOnce(&[String]) -> bool,
    ) -> PrepOutcome {
        use ActionKeyOutcome as AK;
        use PrepOutcome::*;
        use TraceErr as TE;
        let CompilePrep { version, direct_key, direct: eligible, clang_pp, source_hash, source_stat, source_flags } = prep;
        if let Some(p) = resolve_under(&ctx.cwd, parsed.dep_file.as_ref().unwrap_or(&parsed.output_file)).parent() {
            let _ = create_dir_all(p);
        }
        let prep_started = SystemTime::now();
        let Some(pp) = run_preprocessor(compiler, parsed, ctx, parsed.trace_eligible(), clang_pp) else {
            return Passthrough("preprocessor failed");
        };
        if probes::stderr_has_date_time(&pp.stderr) {
            return Passthrough(TIME_REASON);
        }
        if probes::stdout_has_date_time_pragma(&pp.stdout) {
            return Passthrough("date-time diagnostic suppressed by pragma");
        }
        if !deps_ok(&pp.dependencies) {
            return Stale;
        }
        let scan = match compute_action_key(&version, parsed, &pp, &source_hash, &source_stat, prep_started, ctx) {
            AK::Ok(s) => s,
            AK::TimeMacro => return Passthrough(TIME_REASON),
            AK::Unreadable => return Passthrough("dependency list unreadable"),
        };
        let dp = if scan.prep_tainted {
            Retryable
        } else if !eligible {
            Disabled
        } else if is_direct_uncacheable(&direct_key, &scan.action_key) {
            Uncacheable(None)
        } else {
            match trace_from_pp(parsed, &pp, ctx, prep_started) {
                Err(TE::Retryable) => Retryable,
                Err(TE::Uncacheable) => Uncacheable(None),
                Ok(mut t) => 'dp: {
                    let ok = if !clang_pp {
                        source_flags.gcc_raw_safe && scan.all_gcc_safe && gcc_defines_safe(&parsed.canonical_args)
                    } else if source_flags.has_rewrite_sentinel || scan.any_sentinel {
                        false
                    } else if source_flags.no_probes && scan.all_no_probes && gcc_defines_safe(&parsed.canonical_args) {
                        true
                    } else if let Ok(dd) = from_utf8(&pp.stdout) {
                        match run_clang_rewrite_includes(compiler, parsed, ctx) {
                            Ok(rw) => {
                                let (found, mut ok) = probes::scan_clang_rewrite(&ctx.cwd, dd, &rw, parsed.lang_mode);
                                for p in &found {
                                    match t.record_probe(p) {
                                        Ok(()) => {}
                                        Err(TE::Retryable) => break 'dp Retryable,
                                        Err(TE::Uncacheable) => ok = false,
                                    }
                                }
                                if let Err(TE::Retryable) = t.verify_tainted_probes(|| {
                                    let mode = if parsed.is_clang
                                        && parsed.has_sys_header_deps
                                        && (parsed.dep_flags.iter().any(|f| f == "-MMD")
                                            || parsed.show_includes == Some(ShowIncludes::User))
                                    {
                                        "-MMD"
                                    } else {
                                        "-MD"
                                    };
                                    Some(dep_path_set(
                                        &ctx.cwd,
                                        &preprocess(compiler, parsed, ctx, mode, false, false, clang_pp)?.1,
                                    ))
                                }) {
                                    break 'dp Retryable;
                                }
                                ok
                            }
                            Err(TE::Retryable) => break 'dp Retryable,
                            Err(TE::Uncacheable) => false,
                        }
                    } else {
                        false
                    };
                    if !ok {
                        break 'dp Uncacheable(Some(Box::new(t.into_search())));
                    }
                    match t.finish() {
                        Ok(s) if s.unchanged() => DirectPrep::Ready(Box::new(s)),
                        Ok(_) | Err(TE::Retryable) => Retryable,
                        Err(TE::Uncacheable) => Uncacheable(None),
                    }
                }
            }
        };
        let mut depfile = pp.depfile;
        if depfile.is_none() && parsed.dep_file.is_some() && !matches!(dp, DirectPrep::Ready(_) | Retryable) {
            depfile = resolve_mmd_dep(compiler, parsed, ctx, &scan.headers, clang_pp);
            if depfile.is_none() {
                return Passthrough("dependency list unreadable");
            }
        }
        PrepOutcome::Ready(Box::new(Self {
            response_files: parsed.response_files.clone(),
            action_key: scan.action_key,
            direct_key,
            cwd: ctx.cwd.clone(),
            input_file: parsed.input_file.clone(),
            output_file: parsed.output_file.clone(),
            source_hash: source_hash.to_hex().to_string(),
            source_stat: Some(source_stat),
            headers: scan.headers,
            header_stats: scan.header_stats,
            direct_prep: dp,
            dep_file: parsed.dep_file.clone(),
            depfile,
            profile_inputs: parsed.profile_inputs.clone(),
            profile_stats: parsed.profile_stats.clone(),
            profile_link_stats: parsed.profile_link_stats.clone(),
            show_includes: parsed.show_includes.map(|_| clang_cl::extract_show_includes(&pp.stderr)),
            plugin_inputs: parsed
                .plugin_args
                .iter()
                .filter(|(f, v, _)| f != "-add-plugin" && !v.is_empty())
                .map(|(_, v, fs)| (v.clone(), fs.clone()))
                .collect(),
            action_cache_max_bytes: ctx.action_cache_max_bytes,
        }))
    }
}

fn bin_stem_lower(tok: &str) -> String {
    let base = tok.rsplit(['/', '\\']).next().unwrap_or(tok).to_ascii_lowercase();
    base.strip_suffix(".exe").unwrap_or(&base).to_string()
}

fn is_supported_cc_binary(compiler: &str) -> bool {
    let base = bin_stem_lower(compiler);
    is_clang_cl_driver(compiler)
        || matches!(base.as_str(), "clang" | "clang++" | "cc" | "c++" | "gcc" | "g++")
        || ["clang-", "clang++-", "gcc-", "g++-"].iter().any(|p| base.starts_with(p))
}

fn source_ext_is_cpp(path: &Path) -> Option<bool> {
    match path.extension()?.to_str()? {
        "cc" | "cpp" | "cxx" | "C" | "mm" | "ii" => Some(true),
        "c" | "m" | "i" => Some(false),
        _ => None,
    }
}

fn flag_takes_separate_arg(f: &str) -> bool {
    [
        "-I",
        "-isystem",
        "-iquote",
        "-idirafter",
        "-include",
        "-imacros",
        "-D",
        "-U",
        "-x",
        "-target",
        "-arch",
        "-isysroot",
        "-iframework",
        "-F",
        "-L",
        "-l",
        "--sysroot",
    ]
    .contains(&f)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CompDir {
    Empty,
    DebugRel,
    DebugAbs,
    FileRel,
    FileAbs,
}

fn is_abs_compilation_dir(dir: &str) -> bool {
    dir.starts_with(['/', '\\'])
        || (dir.len() >= 3
            && dir.as_bytes()[0].is_ascii_alphabetic()
            && dir.as_bytes()[1] == b':'
            && matches!(dir.as_bytes()[2], b'/' | b'\\'))
}

// Deterministic integrated-assembler flags. `-Wa,-fdebug-compilation-dir,<dir>` is accepted as
// canonical, but does NOT suppress `cwd` for C/C++ or ThinLTO IR because Clang appends the real
// `-fdebug-compilation-dir=<cwd>` after it in `-cc1`.
fn assembler_flag(arg: &str) -> bool {
    let Some(mut it) = arg.strip_prefix("-Wa,").filter(|r| !r.is_empty()).map(|r| r.split(',')) else {
        return false;
    };
    while let Some(o) = it.next() {
        match o {
            "--crel" | "--no-crel" | "--allow-experimental-crel" => {}
            "-fdebug-compilation-dir" => {
                if it.next().filter(|s| !s.is_empty()).is_none() {
                    return false;
                }
            }
            _ => return false,
        }
    }
    true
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
    let mut files = vec![];
    for (off, c) in
        once((0, val)).chain(val.match_indices('=').map(|(p, _)| (p + 1, &val[p + 1..]))).filter(|(_, s)| !s.is_empty())
    {
        let abs = resolve_under(cwd, Path::new(c));
        match metadata(&abs) {
            Ok(m) if m.is_file() => files.push((
                off,
                profile_input_stat_and_digest(db, &abs)
                    .map(|(h, _)| h)
                    .ok_or_else(|| format!("unreadable file in -Xclang {next}"))?,
            )),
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
    let obs = if is_add { vec![] } else { observe_plugin_value(db, cwd, next, val).map_err(|e| (e, consumed))? };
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum GnuMode {
    Posix,
    ClangPassthrough,
    ClangClNative,
}

fn next_arg<'a>(args: &'a [String], i: usize, flag: &str, mode: GnuMode) -> Result<(&'a str, usize), Vec<String>> {
    let raw = args.get(i + 1).ok_or_else(|| vec![format!("flag {flag} without a value")])?;
    if mode == GnuMode::ClangPassthrough {
        strip_clang_passthrough(raw).map(|v| (v, 2)).ok_or_else(|| vec![format!("flag {flag} without a /clang: value")])
    } else {
        Ok((raw, 2))
    }
}

fn next_xclang<'a>(args: &'a [String], i: usize, tok: &'a str, mode: GnuMode) -> Result<(&'a str, usize), Vec<String>> {
    if tok == "-Xclang" {
        next_arg(args, i, &args[i], mode)
    } else {
        tok.strip_prefix("-Xclang=").filter(|v| !v.is_empty()).map(|v| (v, 1)).ok_or_else(|| vec![unsupported(&args[i])])
    }
}

fn parse_cacheable_compile(db: &ProjectDb, compiler: &str, args: &[String], cwd: &Path) -> Result<ParsedCompile, Vec<String>> {
    use flags::AllowVerdict::*;
    let err = |s: &str| Err(vec![s.into()]);
    if !is_supported_cc_binary(compiler) {
        return err("not a C/C++ compiler driver");
    }

    let Some((args, response_files)) = ResponseFiles::expand(args, cwd) else { return err("unsupported response file") };
    let is_clang_cl = is_clang_cl_driver(compiler);
    let is_clang = is_clang_cl || bin_stem_lower(compiler).starts_with("clang");
    let mut obstacles = vec![];
    let mut push = |r: String| {
        if !obstacles.contains(&r) {
            obstacles.push(r);
        }
    };
    let (mut saw_unknown, mut has_c, mut has_sys_header_deps, mut has_md) = (false, false, false, false);
    let (mut direct_allowed, mut g_record, mut f_record, mut after_dd, mut thinlto_blocked) = (true, false, false, false, false);
    let (mut debug_native, mut debug_pt): (bool, Option<bool>) = (false, None);
    let (mut no_cv_native, mut no_cv_pt): (bool, Option<bool>) = (false, None);
    let (mut cd_native, mut cd_pt): (Option<CompDir>, Option<CompDir>) = (None, None);
    let mut has_gcodeview = false;
    let mut msvc_pins = 0u8;
    let mut output_spelling: Option<String> = None;
    let (mut dep_file, mut input_file, mut isysroot, mut ac_cfg, mut show_includes, mut thinlto_index) =
        (None, None, None, None, None, None);
    let has_thinlto_arg =
        is_clang && args.iter().any(|x| strip_clang_passthrough(x).unwrap_or(x).starts_with("-fthinlto-index="));
    let (
        mut dep_flags,
        mut dep_target_flags,
        mut canonical_args,
        mut preprocess_args,
        mut content_paths,
        mut profile_inputs,
        mut profile_stats,
        mut profile_link_stats,
        mut plugin_args,
    ) = (vec![], vec![], vec![], vec![], vec![], vec![], vec![], vec![], vec![]);
    let (mut x_lang, mut objc_cpp, mut std_opt, mut target, mut ms_compat) = (None, None, None, None, None);
    let push_in = |inp: &mut Option<PathBuf>, tok: &str, seen_unk: bool| -> Result<(), Vec<String>> {
        if inp.replace(PathBuf::from(tok)).is_some() && !seen_unk {
            return Err(vec!["more than one input file".into()]);
        }
        Ok(())
    };

    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if is_clang_cl && (after_dd || a == "--") {
            if after_dd {
                push_in(&mut input_file, a, saw_unknown)?;
            } else {
                after_dd = true;
            }
            canonical_args.push(a.clone());
            preprocess_args.push(a.clone());
            i += 1;
            continue;
        }
        let mode = if is_clang_cl {
            if a.starts_with("/clang:") || a.starts_with("-clang:") {
                if strip_clang_passthrough(a).is_none() {
                    saw_unknown = true;
                    push(unsupported(a));
                    i += 1;
                    continue;
                }
                GnuMode::ClangPassthrough
            } else {
                use MsvcStep::*;
                let step = clang_cl::classify_msvc(&args, i, cwd)?;
                let (n, both) = match step {
                    NotMsvc if a.starts_with('-') => (0, false),
                    Compile => {
                        has_c = true;
                        (1, false)
                    }
                    Show(s) => {
                        show_includes = Some(s);
                        (1, false)
                    }
                    Output(v) => {
                        if output_spelling.replace(v.into()).is_some() {
                            return err("repeated /Fo");
                        }
                        (1, false)
                    }
                    Fi => {
                        thinlto_blocked = true;
                        canonical_args.push(a.clone());
                        (1, false)
                    }
                    Hazard => {
                        saw_unknown = true;
                        push(clang_cl::hazard_msg(a));
                        (1, false)
                    }
                    Unknown => {
                        saw_unknown = true;
                        push(unsupported(a));
                        (1, false)
                    }
                    Keep(n, bit) => {
                        msvc_pins |= bit;
                        (n, true)
                    }
                    Allowed(f) => {
                        msvc_pins |= u8::from(f == "X") * PIN_NOSTD;
                        debug_native |= matches!(f, "Z7" | "Zi");
                        if matches!(f, "TP" | "TC") {
                            thinlto_blocked = true;
                            x_lang = Some(f == "TP");
                        } else if let Some(s) = f.strip_prefix("std:") {
                            std_opt = Some(match s {
                                "c++latest" | "c++23preview" => "c++23",
                                "clatest" => "c23",
                                o => o,
                            });
                        }
                        (1, true)
                    }
                    NotMsvc => {
                        if let Some(rest) = a.strip_prefix('/')
                            && !(cfg!(unix) && rest.contains('/') && source_ext_is_cpp(Path::new(a)).is_some())
                        {
                            saw_unknown = true;
                            push(unsupported(a));
                            (1, false)
                        } else {
                            push_in(&mut input_file, a, saw_unknown)?;
                            (1, true)
                        }
                    }
                };
                if n > 0 {
                    if both {
                        canonical_args.extend_from_slice(&args[i..i + n]);
                        preprocess_args.extend_from_slice(&args[i..i + n]);
                    }
                    i += n;
                    continue;
                }
                GnuMode::ClangClNative
            }
        } else if !a.starts_with('-') {
            push_in(&mut input_file, a, saw_unknown)?;
            canonical_args.push(a.clone());
            preprocess_args.push(a.clone());
            i += 1;
            continue;
        } else {
            GnuMode::Posix
        };

        let (pt, tok) = if mode == GnuMode::ClangPassthrough { (&a[..7], &a[7..]) } else { ("", a.as_str()) };
        let content = file_flag(CONTENT_FLAGS, tok);
        let (step, keep) = if let Some((prefix, raw_path)) = content.or_else(|| file_flag(PROFILE_FLAGS, tok)) {
            let abs = resolve_under(cwd, Path::new(raw_path));
            if let Some((digest, stat)) = profile_input_stat_and_digest(db, &abs) {
                if content.is_some() {
                    canonical_args.push(format!("{pt}{prefix}blake3:{digest}"));
                    preprocess_args.push(a.clone());
                    content_paths.push(a.clone());
                } else if let Some(links) = profile_symlink_stats(&abs) {
                    canonical_args.push(format!("{pt}{prefix}blake3:{digest}"));
                    profile_inputs.push((abs, digest));
                    profile_stats.push(stat);
                    profile_link_stats.push(links);
                } else {
                    push(format!("unreadable file in {prefix}"));
                }
            } else {
                push(format!("unreadable file in {prefix}"));
            }
            (1, false)
        } else if mode != GnuMode::ClangClNative && tok == "-c" {
            has_c = true;
            (1, false)
        } else if mode == GnuMode::ClangPassthrough && tok.starts_with("-o") {
            push(unsupported(a));
            (1, false)
        } else if mode != GnuMode::ClangClNative
            && ((output_spelling.is_some() && tok.starts_with("-o")) || (dep_file.is_some() && tok.starts_with("-MF")))
        {
            return err("repeated -o or -MF");
        } else if mode != GnuMode::ClangClNative
            && let Some((flag, rest)) = (if mode == GnuMode::ClangPassthrough {
                ["-MF", "-MT", "-MQ"].as_slice()
            } else {
                ["-o", "-MF", "-MT", "-MQ"].as_slice()
            })
            .iter()
            .find_map(|&f| tok.strip_prefix(f).map(|r| (f, r)))
        {
            let (val, step) = if rest.is_empty() { next_arg(&args, i, a, mode)? } else { (rest, 1) };
            match flag {
                "-o" => output_spelling = Some(val.into()),
                "-MF" => dep_file = Some(val.into()),
                _ => dep_target_flags.extend([flag.into(), val.into()]),
            }
            (step, false)
        } else if mode != GnuMode::ClangClNative && matches!(tok, "-MD" | "-MMD" | "-MP") {
            if tok != "-MP" && replace(&mut has_md, true) {
                return err("repeated -MD or -MMD");
            }
            dep_flags.push(tok.into());
            (1, false)
        } else if tok.starts_with("-M")
            || (mode != GnuMode::Posix && (tok.starts_with("-F") || tok.starts_with("-iframework") || tok == "-isysroot"))
        {
            saw_unknown = true;
            push(unsupported(a));
            (1, false)
        } else if tok == "-mllvm" {
            let (next, step) = next_arg(&args, i, a, mode)?;
            let ok = flags::mllvm(next);
            if !ok {
                push(unsupported(&format!("-mllvm {next}")));
            }
            (step, ok)
        } else if tok == "-Xclang" || tok.starts_with("-Xclang=") {
            let (next, step) = next_xclang(&args, i, tok, mode)?;
            if flags::xclang(next) {
                has_sys_header_deps |= next == "-sys-header-deps";
                (step, true)
            } else if next == "-target-feature" {
                let f2 = args.get(i + step).and_then(|s| {
                    let t = if mode == GnuMode::ClangPassthrough { strip_clang_passthrough(s)? } else { s.as_str() };
                    next_xclang(&args, i + step, t, mode).ok()
                });
                match f2 {
                    Some((f, s2)) if xclang_target_feature(f) => (step + s2, true),
                    Some((f, s2)) => (step + s2, {
                        push(unsupported(&format!("-Xclang {next} -Xclang {f}")));
                        false
                    }),
                    None => (step, {
                        push(unsupported(&format!("-Xclang {next}")));
                        false
                    }),
                }
            } else if mode != GnuMode::ClangPassthrough && (next == "-add-plugin" || next.starts_with("-plugin-arg-")) {
                let cfg = ac_cfg.get_or_insert_with(|| load_action_cache_cfg(db, cwd));
                let step =
                    match parse_xclang_plugin(db, is_clang, &args, i, next, step, cwd, &cfg.clang_plugins, &mut plugin_args) {
                        Ok(n) => n,
                        Err((r, n)) => {
                            push(r);
                            n
                        }
                    };
                (step, false)
            } else {
                push(if step == 1 { unsupported(a) } else { unsupported(&format!("-Xclang {next}")) });
                (step, false)
            }
        } else if is_clang && let Some(idx) = tok.strip_prefix("-fthinlto-index=") {
            if idx.is_empty() || thinlto_index.replace(PathBuf::from(idx)).is_some() {
                push(unsupported(a));
            }
            (1, false)
        } else if let Some(rest) = tok.strip_prefix("-x") {
            let (lang, step) = if rest.is_empty() { next_arg(&args, i, a, mode)? } else { (rest, 1) };
            let ok = supported_language(lang) || (lang == "ir" && has_thinlto_arg);
            if !ok {
                push(if step == 1 { unsupported(a) } else { unsupported(&format!("-x {lang}")) });
            } else {
                thinlto_blocked |= !matches!(lang, "ir" | "none");
                if input_file.is_none() {
                    x_lang = match lang {
                        "c++" | "objective-c++" => Some(true),
                        "c" | "objective-c" => Some(false),
                        _ => None,
                    };
                }
            }
            (step, ok)
        } else if flag_takes_separate_arg(tok) {
            let (next, step) = next_arg(&args, i, a, mode)?;
            thinlto_blocked |= matches!(tok, "-include" | "-imacros" | "-B");
            if matches!(tok, "-isysroot" | "--sysroot") {
                isysroot = Some(resolve_under(cwd, Path::new(next)));
            } else if tok == "-target" {
                target = Some(next);
            }
            (step, true)
        } else if let Some((flag @ ("-fdebug-compilation-dir" | "-ffile-compilation-dir"), dir)) = tok.split_once('=') {
            let cd = if dir.is_empty() {
                CompDir::Empty
            } else if flag == "-ffile-compilation-dir" {
                if is_abs_compilation_dir(dir) { CompDir::FileAbs } else { CompDir::FileRel }
            } else if is_abs_compilation_dir(dir) {
                CompDir::DebugAbs
            } else {
                CompDir::DebugRel
            };
            if mode == GnuMode::ClangPassthrough {
                cd_pt = Some(cd);
            } else {
                cd_native = Some(cd);
            }
            (1, true)
        } else if tok.strip_prefix("--gcc-toolchain=").is_some_and(|v| !v.is_empty()) {
            direct_allowed = false;
            (1, true)
        } else if assembler_flag(tok) {
            canonical_args.push(a.clone());
            (1, false)
        } else if flags::driver(tok, is_clang) || (is_clang_cl && flags::driver_clang_cl(tok)) {
            if let Some(rest) = tok.strip_prefix("--sysroot=").filter(|r| !r.is_empty()) {
                isysroot = Some(resolve_under(cwd, Path::new(rest)));
            }
            let is_pt = mode == GnuMode::ClangPassthrough;
            match tok {
                "-grecord-command-line" | "-grecord-gcc-switches" => g_record = true,
                "-gno-record-command-line" | "-gno-record-gcc-switches" => g_record = false,
                "-frecord-command-line" | "-frecord-gcc-switches" => f_record = true,
                "-fno-record-command-line" | "-fno-record-gcc-switches" => f_record = false,
                "-gno-codeview-command-line" if is_clang => {
                    if is_pt {
                        no_cv_pt = Some(true);
                    } else {
                        no_cv_native = true;
                    }
                }
                "-gcodeview-command-line" if is_clang => {
                    if is_pt {
                        no_cv_pt = Some(false);
                    } else {
                        no_cv_native = false;
                    }
                }
                "-g0" if is_clang => {
                    if is_pt {
                        debug_pt = Some(false);
                    } else if !is_clang_cl {
                        debug_native = false;
                    }
                }
                "-nostdinc" if is_clang => msvc_pins |= PIN_NOSTD,
                _ => {}
            }
            if is_clang {
                has_gcodeview |= tok == "-gcodeview";
                if matches!(
                    tok,
                    "-g" | "-g1" | "-g2" | "-g3" | "-ggdb" | "-gline-tables-only" | "-gcodeview" | "-gcodeview-ghash"
                ) || tok.starts_with("-gdwarf")
                {
                    if is_pt {
                        debug_pt = Some(true);
                    } else {
                        debug_native = true;
                    }
                }
                if tok.starts_with("-fmsc-version=") || tok.starts_with("-fms-compatibility-version=") {
                    msvc_pins |= PIN_MSVER;
                }
            }
            (1, true)
        } else if mode == GnuMode::ClangPassthrough {
            saw_unknown = true;
            push(unsupported(a));
            (1, false)
        } else {
            let cfg = ac_cfg.get_or_insert_with(|| load_action_cache_cfg(db, cwd));
            let v = flags::check_user_allowed(tok, &cfg.allow_flags);
            if v != Admitted {
                saw_unknown = true;
                push(if v == DeniedHazard { clang_cl::hazard_msg(a) } else { unsupported(a) });
            }
            (1, v == Admitted)
        };
        if keep {
            if let Some(s) = tok.strip_prefix("-std=") {
                std_opt = Some(s);
            } else if tok == "-ansi" {
                std_opt = Some("-ansi");
            } else if matches!(tok, "-ObjC++" | "-ObjC") {
                objc_cpp = Some(tok == "-ObjC++");
            } else if let Some(t) = tok.strip_prefix("--target=") {
                target = Some(t);
            } else if matches!(tok, "-fms-compatibility" | "-fno-ms-compatibility") {
                ms_compat = Some(tok == "-fms-compatibility");
            }
            canonical_args.extend_from_slice(&args[i..i + step]);
            preprocess_args.extend_from_slice(&args[i..i + step]);
        }
        i += step;
    }

    if !has_c {
        return err(if is_clang_cl { "no /c" } else { "no -c" });
    }
    if !obstacles.is_empty() {
        return Err(obstacles);
    }
    let Some(input_file) = input_file else { return err("no input file") };
    if let Some(ref idx) = thinlto_index {
        if has_md
            || dep_file.is_some()
            || show_includes.is_some()
            || !plugin_args.is_empty()
            || !content_paths.is_empty()
            || thinlto_blocked
            || objc_cpp.is_some()
            || source_ext_is_cpp(&input_file).is_some()
        {
            return Err(vec![unsupported(&format!("-fthinlto-index={}", idx.display()))]);
        }
    } else if source_ext_is_cpp(&input_file).is_none() {
        let ext = input_file.extension().map_or_default(|e| e.to_string_lossy());
        return Err(vec![format!("input is not a C/C++ source (.{ext})")]);
    }
    if !resolve_under(cwd, &input_file).is_file() {
        return err("input file not found");
    }
    let Some(output_spelling) = output_spelling else { return err(if is_clang_cl { "no /Fo" } else { "no -o" }) };
    let output_file = if is_clang_cl { clang_cl::resolve_fo_output(&output_spelling) } else { PathBuf::from(&output_spelling) };
    if !has_md && (dep_file.is_some() || !dep_flags.is_empty() || !dep_target_flags.is_empty()) {
        return err(if is_clang_cl {
            "dependency flags without /clang:-MD or /clang:-MMD"
        } else {
            "dependency flags without -MD or -MMD"
        });
    }
    if is_clang_cl && show_includes == Some(ShowIncludes::User) && dep_flags.iter().any(|f| f == "-MD") {
        return err("/showIncludes:user conflicts with /clang:-MD");
    }
    if output_file == Path::new("-") || dep_file.as_deref() == Some(Path::new("-")) {
        return err("output to stdout");
    }
    if has_md && dep_file.is_none() {
        dep_file = Some(if is_clang_cl {
            let Some(stem) =
                input_file.to_str().and_then(|s| s.rsplit(['/', '\\']).next()).and_then(|b| Path::new(b).file_stem()?.to_str())
            else {
                return err("non-UTF-8 input filename for default depfile");
            };
            PathBuf::from(format!("{stem}.d"))
        } else {
            output_file.with_extension("d")
        });
    }
    if dep_file.as_ref().is_some_and(|p| resolve_under(cwd, p) == resolve_under(cwd, &output_file)) {
        return err("depfile is the object file");
    }

    let is_cpp = objc_cpp.or(x_lang).unwrap_or_else(|| {
        let s = bin_stem_lower(compiler);
        s.ends_with("++") || s.starts_with("clang++-") || s.starts_with("g++-") || source_ext_is_cpp(&input_file) == Some(true)
    });
    let lang_mode = probes::LangMode::from_std(is_cpp, std_opt);
    let msvc_target = if is_clang_cl {
        ms_compat.unwrap_or(true)
    } else {
        ms_compat.unwrap_or_else(|| target.map_or(cfg!(target_env = "msvc"), |t| t.to_ascii_lowercase().contains("-msvc")))
    };
    let debug_info = debug_pt.unwrap_or(debug_native);
    let no_cv_cmd = no_cv_pt.unwrap_or(no_cv_native);
    let effective_cd = cd_pt.or(cd_native);
    let explicit_compilation_dir = !matches!(effective_cd, None | Some(CompDir::Empty));
    let abs_cd = matches!(effective_cd, Some(CompDir::DebugAbs | CompDir::FileAbs));
    let effective_relative_file_cd = effective_cd == Some(CompDir::FileRel);
    let codeview_default = is_clang_cl || (is_clang && msvc_target);
    let key_output_spelling = (codeview_default && debug_info) || has_gcodeview;
    let key_abs_output_path = key_output_spelling && abs_cd;
    let thinlto_raw_args = thinlto_index.is_some().then(|| args.to_vec());
    let recorded_args = (g_record || f_record || (codeview_default && debug_info && !no_cv_cmd)).then(|| args.into_owned());
    Ok(ParsedCompile {
        recorded_args,
        response_files,
        input_file,
        output_file,
        output_spelling,
        dep_file,
        dep_flags,
        dep_target_flags,
        explicit_compilation_dir,
        effective_relative_file_cd,
        is_clang,
        is_clang_cl,
        show_includes,
        key_output_spelling,
        key_abs_output_path,
        msvc_pins,
        has_sys_header_deps,
        direct_allowed,
        isysroot,
        content_paths,
        profile_inputs,
        profile_stats,
        profile_link_stats,
        plugin_args,
        canonical_args,
        preprocess_args,
        lang_mode,
        msvc_target,
        thinlto_index,
        thinlto_raw_args,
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
    if parsed.show_includes == Some(ShowIncludes::User) {
        let (out, raw_dep) = preprocess(compiler, parsed, ctx, "-MMD", trace, true, clang_pp)?;
        let dependencies = if parsed.is_clang && parsed.has_sys_header_deps {
            parse_makefile_deps(&raw_dep)
        } else {
            parse_makefile_deps(&preprocess(compiler, parsed, ctx, "-M", false, false, clang_pp)?.1)
        };
        let depfile = parsed.dep_file.is_some().then_some(raw_dep);
        return Some(PreprocessResult { stdout: out.stdout, stderr: out.stderr, depfile, dependencies });
    }
    let filtered = parsed.dep_flags.iter().any(|f| f == "-MMD");
    let has_sys = parsed.has_sys_header_deps || parsed.show_includes == Some(ShowIncludes::All);
    let deferred_mmd = filtered && !(parsed.is_clang && has_sys);
    let mode = if filtered && !deferred_mmd { "-MMD" } else { "-MD" };
    let (out, raw_dep) = preprocess(compiler, parsed, ctx, mode, trace, true, clang_pp)?;
    let dependencies = parse_makefile_deps(&raw_dep);
    let depfile = (parsed.dep_file.is_some() && !deferred_mmd).then_some(raw_dep);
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
) -> Option<(Output, String)> {
    let arg = |cmd: &mut Command, f: &str| {
        if parsed.is_clang_cl {
            cmd.arg(format!("/clang:{f}"))
        } else {
            cmd.arg(f)
        };
    };
    let (pre, post) = split_dd(&parsed.preprocess_args);
    let mut cmd = user_exec_cmd(compiler);
    cmd.current_dir(&ctx.cwd).arg(if parsed.is_clang_cl { "/E" } else { "-E" });
    ActionExecCtx::apply_env(&mut cmd, &ctx.env);
    if trace {
        TRACE_FLAGS.iter().for_each(|f| arg(&mut cmd, f));
        if clang_pp {
            arg(&mut cmd, "-dD");
        }
    } else if detect_time {
        arg(&mut cmd, "-v");
    }
    if detect_time {
        if let Some(si) = parsed.show_includes {
            cmd.arg(si.cli_flag());
        }
        cmd.args(strip_warning_overrides(pre, parsed.is_clang_cl));
        if clang_pp {
            arg(&mut cmd, "-Wno-everything");
        }
        ["-Wdate-time", "-Wno-error=date-time", "-Wsystem-headers", "-fdiagnostics-show-option"]
            .iter()
            .for_each(|f| arg(&mut cmd, f));
    } else {
        if parsed.show_includes == Some(ShowIncludes::All) && mode == "-MMD" {
            cmd.arg(ShowIncludes::All.cli_flag());
        }
        cmd.args(pre);
    }
    let parent = resolve_under(&ctx.cwd, parsed.dep_file.as_ref().unwrap_or(&parsed.output_file)).parent()?.to_path_buf();
    create_dir_all(&parent).ok()?;
    let path = parent.join(format!(".layr-cc-dep.{}.{}.tmp", id(), TMP_SEQ.fetch_add(1, Ordering::Relaxed)));
    File::create_new(&path).ok()?;
    let tmp = DropGuard::new(path, |p| {
        let _ = remove_file(p);
    });
    arg(&mut cmd, mode);
    arg(&mut cmd, "-MF");
    arg(&mut cmd, tmp.to_str()?);
    if parsed.dep_flags.iter().any(|f| f == "-MP") {
        arg(&mut cmd, "-MP");
    }
    if parsed.dep_target_flags.is_empty() {
        arg(&mut cmd, "-MQ");
        arg(&mut cmd, &parsed.output_spelling);
    } else {
        parsed.dep_target_flags.iter().for_each(|t| arg(&mut cmd, t));
    }
    cmd.args(post);
    let out = cmd.output().ok().filter(|o| o.status.success())?;
    let dep = read_to_string(&*tmp).ok().filter(|d| !d.is_empty())?;
    Some((out, dep))
}

fn hash_terminated(hasher: &mut Hasher, bytes: &[u8]) {
    hasher.update(bytes).update(b"\0");
}

fn hash_sized(hasher: &mut Hasher, bytes: &[u8]) {
    hasher.update(&(bytes.len() as u64).to_le_bytes()).update(bytes);
}

fn hash_strs<'a>(h: &mut Hasher, items: impl IntoIterator<Item = &'a String>) {
    for s in items {
        hash_terminated(h, s.as_bytes());
    }
}

fn compile_key(
    domain: &[u8],
    version: &str,
    parsed: &ParsedCompile,
    ctx: &ActionExecCtx,
    include_cwd: bool,
    recorded_override: Option<&[String]>,
) -> Hasher {
    let mut hasher = Hasher::new();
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
    let is_msvc_driver = parsed.is_clang_cl || (parsed.is_clang && parsed.msvc_target);
    for &var in CODEGEN_ENV_VARS {
        if (parsed.is_clang && var == "PATH") || (!is_msvc_driver && CLANG_CL_ONLY_ENV_VARS.contains(&var)) {
            continue;
        }
        if let Some(val) = ctx.env.get(var) {
            hasher.update(b"env:").update(var.as_bytes()).update(b"=");
            hash_terminated(&mut hasher, val.as_bytes());
        }
    }
    if is_msvc_driver && (parsed.msvc_pins & PIN_MSVER) == 0 {
        hasher.update(b"\0msvc-cl\0");
        match ctx.env.get("PATH").and_then(|p| crate::adapters::executable_path("cl.exe", p, &ctx.cwd)) {
            Some(cl) => {
                let canon = canonicalize(&cl).unwrap_or(cl);
                match crate::digest_cache::hash_file_blake3_cached(&canon) {
                    Ok(digest) => {
                        hash_terminated(&mut hasher, canon.as_os_str().as_encoded_bytes());
                        hash_terminated(&mut hasher, digest.as_bytes());
                    }
                    Err(_) => {
                        hash_terminated(&mut hasher, b"unreadable");
                        hash_terminated(&mut hasher, canon.as_os_str().as_encoded_bytes());
                    }
                }
            }
            None => hash_terminated(&mut hasher, b"none"),
        }
    }
    if parsed.key_output_spelling {
        hasher.update(b"\0out\0");
        hash_terminated(&mut hasher, parsed.output_spelling.as_bytes());
        if parsed.key_abs_output_path {
            let abs_out = normalize_lexical(&resolve_under(&ctx.cwd, &parsed.output_file));
            hasher.update(b"\0abs-out\0");
            hash_terminated(&mut hasher, abs_out.as_os_str().as_encoded_bytes());
        }
    }

    // Output and dependency flags normally do not affect the object.
    // Once embedded, the complete argument sequence is part of its contents.
    if let Some(recorded) = parsed.recorded_args.as_deref().or(recorded_override) {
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
    all_no_probes: bool,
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
    source_hash: &Hash,
    source_stat: &FileStatKey,
    prep_started: SystemTime,
    ctx: &ActionExecCtx,
) -> ActionKeyOutcome {
    use ActionKeyOutcome::{TimeMacro, Unreadable};
    let is_msvc_driver = parsed.is_clang_cl || (parsed.is_clang && parsed.msvc_target);
    let include_cwd = !parsed.explicit_compilation_dir
        || (is_msvc_driver && parsed.recorded_args.is_some() && !parsed.effective_relative_file_cd);
    let mut hasher = compile_key(b"layr-cc-v4\0", version, parsed, ctx, include_cwd, None);
    if parsed.is_clang_cl {
        for line in String::from_utf8_lossy(&pp.stderr).lines().filter(|l| l.contains("-cc1")) {
            let mut it = line.split_whitespace();
            while let Some(t) = it.next() {
                let t = t.trim_matches('"');
                if t == "-triple"
                    && let Some(v) = it.next()
                {
                    hasher.update(b"\0triple\0");
                    hash_terminated(&mut hasher, v.trim_matches('"').as_bytes());
                } else if t.starts_with("-fms-compatibility-version=") {
                    hasher.update(b"\0msver\0");
                    hash_terminated(&mut hasher, t.as_bytes());
                }
            }
        }
    }
    hash_sized(&mut hasher, &pp.stdout);

    // -E can discard columns used by debug info and __builtin_COLUMN().
    // Include bytes from every input, even when the token stream is identical.
    let input = normalize_lexical(&resolve_under(&ctx.cwd, &parsed.input_file));
    let mut found = false;
    let mut headers = BTreeMap::new();
    let (mut any_sentinel, mut all_no_probes, mut all_gcc_safe) = (false, true, true);
    for dep in &pp.dependencies {
        let path = normalize_lexical(&resolve_under(&ctx.cwd, Path::new(dep)));
        if path == input {
            found = true;
            hasher.update(source_hash.as_bytes());
        } else {
            let Ok((hex, stat, flags)) = hash_and_scan_file_cached(&path) else {
                return Unreadable;
            };
            if flags.has_wdate_time {
                return TimeMacro;
            }
            any_sentinel |= flags.has_rewrite_sentinel;
            all_no_probes &= flags.no_probes;
            all_gcc_safe &= flags.gcc_raw_safe;
            hasher.update(hex.as_bytes());
            let key = path.to_string_lossy().into_owned();
            if let Some((prev, _)) = headers.insert(key, (hex.clone(), stat))
                && prev != hex
            {
                return Unreadable;
            }
        }
    }
    if !found {
        return Unreadable;
    }
    let prep_finished = SystemTime::now();
    let src_now = stat_and_hash_file(&input);
    let mut prep_tainted = !src_now.is_ok_and(|(h, s)| h == source_hash.to_hex().as_str() && s == *source_stat);
    let (header_pairs, header_stats): (Vec<_>, Vec<_>) =
        headers.into_iter().map(|(path, (hex, stat))| ((path, hex), stat)).unzip();
    prep_tainted |= header_stats.iter().any(|s| stat_tainted_during_prep(s, prep_started, prep_finished));
    ActionKeyOutcome::Ok(ActionKeyScan {
        action_key: format!("cc:{}", hex::encode(hasher.finalize().as_bytes())),
        headers: header_pairs,
        header_stats,
        prep_tainted,
        any_sentinel,
        all_no_probes,
        all_gcc_safe,
    })
}

fn compute_direct_key(version: &str, parsed: &ParsedCompile, source_hash: &Hash, ctx: &ActionExecCtx) -> String {
    // Clang-native direct manifest format (invalidates pre-Round-6 manifests).
    let mut hasher = compile_key(b"layr-cc-direct-v11\0", version, parsed, ctx, true, None);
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
    if let Some(si) = parsed.show_includes {
        hasher.update(b"\0show-includes\0");
        hash_terminated(&mut hasher, si.key_tag());
    }
    hasher.update(source_hash.as_bytes());
    format!("dm:{}", hex::encode(hasher.finalize().as_bytes()))
}

/// Parse a Makefile `.d` depfile into the ordered list of dependency paths (skipping the target).
fn parse_makefile_deps(text: &str) -> Vec<String> {
    let mut deps = vec![];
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

fn store_direct_bytes(
    pool: &ObjectPool,
    db: &ProjectDb,
    prepared: &PreparedCompileMiss,
    depfile_override: Option<&str>,
    cap: Option<u64>,
    verified: bool,
) -> u64 {
    if let Ok(DirectStoreOutcome::Stored(n)) = store_direct_manifest(pool, db, prepared, depfile_override, cap, verified) {
        n
    } else {
        0
    }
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

fn direct_uncacheable_lock() -> MutexGuard<'static, HashSet<(String, String)>> {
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

fn inputs_unchanged(p: &PreparedCompileMiss) -> bool {
    let ok = |path: &Path, wh: &str, ws: Option<&FileStatKey>| {
        stat_and_hash_file(path).is_ok_and(|(h, s)| h == wh && ws.is_none_or(|w| *w == s))
    };
    let search_ok = match &p.direct_prep {
        Ready(s) | Uncacheable(Some(s)) => s.unchanged(),
        Uncacheable(None) | Disabled => true,
        Retryable => false,
    };
    (p.source_hash.is_empty() || ok(&resolve_under(&p.cwd, &p.input_file), &p.source_hash, p.source_stat.as_ref()))
        && p.headers.iter().enumerate().all(|(i, (path, wh))| ok(Path::new(path), wh, p.header_stats.get(i)))
        && search_ok
}

fn store_direct_manifest(
    pool: &ObjectPool,
    db: &ProjectDb,
    prepared: &PreparedCompileMiss,
    depfile_override: Option<&str>,
    cap: Option<u64>,
    verified: bool,
) -> Result<DirectStoreOutcome> {
    use DirectStoreOutcome as O;
    if !verified && !inputs_unchanged(prepared) {
        return Ok(O::Retryable);
    }
    if is_direct_uncacheable(&prepared.direct_key, &prepared.action_key) {
        return Ok(O::Uncacheable);
    }
    let search = match &prepared.direct_prep {
        Uncacheable(_) => return Ok(mark_direct_uncacheable(&prepared.direct_key, &prepared.action_key)),
        Disabled | Retryable => return Ok(O::Retryable),
        Ready(s) => s,
    };
    let bytes = to_vec(&DirectManifest {
        action_key: prepared.action_key.clone(),
        headers: prepared.headers.clone(),
        search: (**search).clone(),
        depfile: depfile_override.map(str::to_owned),
        show_includes: prepared.show_includes.clone(),
    })?;
    if cap.is_some_and(|c| bytes.len() as u64 > c) {
        return Ok(O::Retryable);
    }
    let oid = pool.put_blob(&bytes)?;
    upsert_action_row(db, &prepared.direct_key, &oid, bytes.len() as i64)?;
    Ok(O::Stored(bytes.len() as u64))
}

/// The manifest stored under `direct_key`, if every lookup and header it recorded is unchanged.
fn load_valid_manifest(pool: &ObjectPool, db: &ProjectDb, direct_key: &str) -> Result<Option<DirectManifest>> {
    let Some(oid) = lookup_action_oid(db, direct_key)? else { return Ok(None) };
    let Ok(raw) = pool.get_blob(&oid) else { return Ok(None) };
    let Ok(manifest) = from_slice::<DirectManifest>(&raw) else { return Ok(None) };
    let valid = manifest.search.unchanged()
        && manifest.headers.iter().all(|(path, want)| stat_and_hash_file(Path::new(path)).is_ok_and(|(got, _)| got == *want));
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
) -> Result<Option<(String, ObjectId, Option<String>)>> {
    let Some(manifest) = load_valid_manifest(pool, db, direct_key)? else { return Ok(None) };
    let restore = |obj_bytes: &[u8], _store_local: bool| {
        restore_cc_outputs(&ctx.cwd, parsed.dep_file.as_deref(), manifest.depfile.as_deref(), &parsed.output_file, obj_bytes)
    };
    let found = lookup_or_fetch_artifact(pool, db, remote, ctx, &manifest.action_key, Some(direct_key), &restore)?;
    Ok(found.map(|object_id| (manifest.action_key, object_id, manifest.show_includes)))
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
    let is_tlto = key.starts_with("tlto:");
    if let Some(oid) = lookup_action_oid(db, key)?
        && let Ok(raw) = pool.get_blob(&oid)
        && let Ok(obj) = decode_artifact(&raw)
        && (!is_tlto || is_valid_object_bytes(obj))
    {
        restore(obj, true)?;
        let k2 = [key, direct_key.unwrap_or(key)];
        touch_action_keys(db, &k2[..1 + usize::from(direct_key.is_some())]);
        let _ = bump_counter(db, Hit { direct, remote: None });
        return Ok(Some(oid));
    }
    let Some(rem) = remote else { return Ok(None) };
    let mut res = rem.get_action(key);
    let Some((oid, raw)) = res.hit else {
        ActionCache::record_remote_errors(db, &res.errors);
        return Ok(None);
    };
    let mut fail = |msg: &str| {
        res.errors.count += 1;
        res.errors.last_error = Some(msg.into());
        ActionCache::record_remote_errors(db, &res.errors);
        Ok(None)
    };
    let Ok(obj) = decode_artifact(&raw) else { return fail("corrupt remote artifact") };
    if is_tlto && !is_valid_object_bytes(obj) {
        return fail("invalid remote ThinLTO object");
    }
    if ObjectPool::blob_object_id(&raw).ok() != Some(oid) {
        return fail("remote artifact object id mismatch");
    }
    let cap = effective_action_cache_budget(db, &ctx.cwd, ctx.action_cache_max_bytes);
    let fit = cap.is_none_or(|c| raw.len() as u64 <= c);
    let sr: Result<()> = (|| {
        if fit {
            pool.put_blob(&raw)?;
            restore(obj, true)?;
            upsert_action_row(db, key, &oid, raw.len() as i64)?;
            let dm = direct_key.map_or(0, |dk| action_row_bytes(db, dk));
            prune_action_budget(db, cap, &[(key, raw.len() as u64), (direct_key.unwrap_or(""), dm)]);
        } else {
            restore(obj, false)?;
            prune_action_budget(db, cap, &[]);
        }
        Ok(())
    })();
    if let Err(e) = sr {
        ActionCache::record_remote_errors(db, &res.errors);
        return Err(e);
    }
    let _ = bump_counter(db, Hit { direct, remote: Some(&res.errors) });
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

pub(super) fn profile_symlink_stats(path: &Path) -> Option<Vec<FileStatKey>> {
    let mut out = Vec::new();
    for anc in path.ancestors() {
        let meta = std::fs::symlink_metadata(anc).ok()?;
        if meta.file_type().is_symlink() {
            out.push(FileStatKey::of(&meta));
        }
    }
    Some(out)
}

pub(super) fn profile_inputs_unchanged(db: &ProjectDb, p: &PreparedCompileMiss) -> bool {
    p.profile_inputs.iter().enumerate().all(|(i, (path, exp))| {
        profile_input_stat_and_digest(db, path).is_some_and(|(got, stat)| {
            got == *exp
                && p.profile_stats.get(i).is_none_or(|w| *w == stat)
                && p.profile_link_stats.get(i).is_none_or(|w| profile_symlink_stats(path).as_deref() == Some(w.as_slice()))
        })
    })
}

/// Racy-safe BLAKE3 digest for large read-only PGO profile files (`.profdata`, `.afdo`, etc.).
/// Uses a two-tier memo on Unix: process-local memory cache (shared across requests in the daemon)
/// and `profile_digests.json` alongside `meta.sqlite` (avoids re-hashing 300+ MiB `.profdata`
/// across daemonless `layr-cc` invocations). Keys include kernel `ctime` (`ctime_secs`,
/// `ctime_nanos`) in addition to `(dev, ino, size, mtime)` so even equal-length in-place
/// edits with a restored mtime invalidate immediately, and always re-hashes inside the 1-second
/// racy window for both `mtime` and `ctime`. On non-Unix platforms without reliable `ctime`,
/// always re-hashes conservatively. Returns `None` for non-files (e.g. directories).
fn profile_input_stat_and_digest(db: &ProjectDb, path: &Path) -> Option<(String, FileStatKey)> {
    let canon = canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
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
    let res = canonicalize(path).ok()?;
    let mut f = File::open(&res).ok()?;
    let sk = FileStatKey::of(&f.metadata().ok()?);
    let safe = sk.trusted(&f, now_unix());
    // macOS `/usr/bin/{cc,c++,clang,clang++}` are Mach-O `xcrun` shims whose bytes/stat never
    // change across `xcode-select -s` or in-place Xcode upgrades; always probe them live.
    let is_macos_shim = cfg!(target_os = "macos") && res.starts_with("/usr/bin");
    let native = !is_macos_shim && is_native_executable_binary(&res);
    let cp = db.path().with_file_name(COMPILER_DIGESTS_FILE_NAME);
    let env_tag = ["DEVELOPER_DIR", "SDKROOT", "GCC_EXEC_PREFIX", "COMPILER_PATH"]
        .into_iter()
        .map(|k| env.get(k).map(String::as_str).unwrap_or(""))
        .collect::<Vec<_>>()
        .join("\0");
    let pk = format!("{compiler}\0{}\0{env_tag}", res.display());
    let mut map: DigestMap = read_json_file(&cp);
    let hit = safe.then(|| map.get(&pk).filter(|e| e.key == sk)).flatten();
    if native
        && let Some(e) = hit
        && let Some(v) = &e.version_output
    {
        return Some(format!("blake3:{}\n{v}", e.blake3));
    }
    let mut cmd = user_exec_cmd(compiler);
    cmd.current_dir(cwd).arg("--version");
    ActionExecCtx::apply_env(&mut cmd, env);
    let out = cmd.output().ok().filter(|o| o.status.success())?;
    let ver =
        [&out.stdout, &out.stderr].into_iter().map(|b| String::from_utf8_lossy(b).trim().to_owned()).find(|t| !t.is_empty())?;
    let Some(b3) = hit.map(|e| e.blake3.clone()).or_else(|| hash_open_file_blake3(&mut f).ok()) else {
        return Some(format!("{}|{}|{}\n{ver}", res.display(), sk.size, sk.mtime_secs));
    };
    if safe && (native || hit.is_none()) && f.metadata().ok().is_some_and(|m| FileStatKey::of(&m) == sk) {
        map.insert(pk, CachedFileDigest { key: sk, blake3: b3.clone(), version_output: native.then_some(ver.clone()) });
        write_json_file(&cp, &map, "comp");
    }
    Some(format!("blake3:{b3}\n{ver}"))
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
    let expected = 12usize.checked_add(obj_len).context("overflow in action cache artifact length")?;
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
    write_output_file_atomic(&path, &to_vec(&counters)?, "stats")
}

#[cfg(all(test, unix))]
mod flag_tests;
