//! Content-addressed Rust compiler action cache (`layr-rustc` / `RUSTC_WRAPPER=layr-rustc`).
//!
//! Strictly caches single-crate non-incremental `rustc` compilations (`--crate-name <name>`,
//! `--out-dir <dir>` or `-o <file>`, `--emit` containing only `link`/`metadata`/`dep-info`,
//! and NO `-C incremental=...`). Everything else — including incremental workspace builds,
//! `--print`, `-vV`/`-V`/`--version`, `--help`, `-` stdin, `--test` without `--out-dir`,
//! response files (`@...`), and invocations with missing `--extern` paths — passes through
//! transparently to the real `rustc`.
//!
//! Soundness invariants:
//! - Keys on `rustc -vV` + native `rustc` binary BLAKE3 (memoized by
//!   `(canon_path, len, mtime_secs, mtime_nanos)`), invocation `cwd`, Cargo/Rust codegen env vars
//!   (`RUSTC_CODEGEN_ENV_VARS` + all `CARGO_CFG_*`), canonical `rustc` flags, exact root source
//!   file BLAKE3, and content BLAKE3 of every `--extern <name>=<path>` dependency.
//! - Direct Mode dep-info manifest (`rdm:<direct_key>`): after a cache miss succeeds, parses the
//!   emitted `.d` dep-info file to record `(resolved_dep_path, content_blake3_hex)` for every
//!   transitive `.rs`, `include!`, `include_str!`, and `include_bytes!` input, and stores the
//!   multi-file `LRC1` output bundle under `rc:<action_key>` (zstd-compressed in `ObjectPool`).
//! - On subsequent hits, validates every recorded dep file's BLAKE3 using a racy-safe
//!   `(dev, ino, size, mtime)` in-memory cache and restores all output files atomically with
//!   ZERO `rustc` subprocess spawns.

use crate::action_cache::{ActionCacheRemote, ActionExecOutcome, RemoteActionGet};
use crate::digest_cache::{
    dev_has_trusted_ctime, file_stat_key, hash_file_blake3, hash_file_blake3_cached,
    stat_is_outside_racy_window,
};
use anyhow::{anyhow, bail, Context, Result};
use layr_core::{now_unix, ProjectDb};
use layr_objects::{ObjectId, ObjectPool};
use rusqlite::params;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock, RwLock};

const BUNDLE_MAGIC: &[u8; 4] = b"LRC1";
const STATS_FILE_NAME: &str = "rustc_cache_stats.json";
const RUSTC_DIGESTS_FILE_NAME: &str = "rustc_digests.json";
const MAX_MANIFEST_ENTRIES: usize = 8;
static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// Cargo and Rust environment variables that affect `rustc` codegen or `env!()` expansion.
pub const RUSTC_CODEGEN_ENV_VARS: &[&str] = &[
    "CARGO_PKG_NAME",
    "CARGO_PKG_VERSION",
    "CARGO_PKG_VERSION_MAJOR",
    "CARGO_PKG_VERSION_MINOR",
    "CARGO_PKG_VERSION_PATCH",
    "CARGO_PKG_VERSION_PRE",
    "CARGO_PKG_AUTHORS",
    "CARGO_PKG_DESCRIPTION",
    "CARGO_PKG_HOMEPAGE",
    "CARGO_PKG_REPOSITORY",
    "CARGO_PKG_LICENSE",
    "CARGO_PKG_LICENSE_FILE",
    "CARGO_PKG_RUST_VERSION",
    "CARGO_CRATE_NAME",
    "CARGO_BIN_NAME",
    "CARGO_MANIFEST_DIR",
    "OUT_DIR",
    "OPT_LEVEL",
    "TARGET",
    "HOST",
    "RUSTFLAGS",
    "CARGO_ENCODED_RUSTFLAGS",
    "SDKROOT",
    "MACOSX_DEPLOYMENT_TARGET",
    "SOURCE_DATE_EPOCH",
];

fn is_rustc_codegen_env_var(key: &str) -> bool {
    key.starts_with("CARGO_CFG_") || RUSTC_CODEGEN_ENV_VARS.contains(&key)
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
struct PersistedRustcCounters {
    hits: u64,
    #[serde(default)]
    remote_hits: u64,
    #[serde(default)]
    remote_errors: u64,
    misses: u64,
    passthroughs: u64,
}

/// Statistics for `RustcActionCache` (`layr-rustc`), persisted in `rustc_cache_stats.json`.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct RustcCacheStats {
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

/// Explicit execution context so `RustcActionCache` can run safely both in-process and inside
/// a long-lived `layr` daemon (`cc.sock`) serving concurrent `layr-rustc` clients from different
/// working directories and environments.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RustcExecCtx {
    pub cwd: PathBuf,
    /// Full UTF-8 client environment (needed for live `rustc -vV` under rustup proxies and
    /// `# env-dep:` validation discovered after compilation).
    pub env: BTreeMap<String, String>,
    /// True if any client environment key/value was non-UTF-8 and could not be represented
    /// losslessly in `env`; lookup passes through conservatively when set.
    #[serde(default)]
    pub has_non_utf8_env: bool,
    /// Must be `true` to confirm the client captured the full process environment (prevents
    /// older clients that sent only a partial codegen subset from falsely matching `# env-dep:`
    /// entries as unset).
    #[serde(default)]
    pub full_env_captured: bool,
}

impl RustcExecCtx {
    /// Capture the current process working directory and full environment.
    pub fn from_current_process() -> Self {
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let mut env = BTreeMap::new();
        let mut has_non_utf8_env = false;
        for (k, v) in std::env::vars_os() {
            match (k.into_string(), v.into_string()) {
                (Ok(ks), Ok(vs)) => {
                    env.insert(ks, vs);
                }
                _ => {
                    has_non_utf8_env = true;
                }
            }
        }
        Self {
            cwd,
            env,
            has_non_utf8_env,
            full_env_captured: true,
        }
    }
}

/// Metadata captured on a cache miss so the client can invoke the real `rustc` locally
/// (preserving process groups, stdio, signals, and working directory) and then hand the
/// emitted outputs back to `RustcActionCache::store_prepared`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PreparedRustcMiss {
    pub direct_key: String,
    pub cwd: PathBuf,
    pub crate_name: String,
    pub extra_filename: String,
    pub input_file: PathBuf,
    pub output_base_dir: PathBuf,
    pub explicit_output_file: Option<PathBuf>,
    pub explicit_dep_file: Option<PathBuf>,
    pub explicit_emit_files: Vec<PathBuf>,
    pub emit_kinds: Vec<String>,
    pub crate_types: Vec<String>,
    pub is_test: bool,
}

/// Phase-1 lookup outcome for daemon-safe split-phase `layr-rustc` execution.
#[derive(Clone, Debug)]
pub enum RustcLookupOutcome {
    Hit { key: String, object_id: ObjectId },
    Miss(PreparedRustcMiss),
    Passthrough,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct RustcDirectEntry {
    action_key: String,
    /// `(resolved_dep_path, content_blake3_hex)` for every transitive input from `.d`.
    deps: Vec<(String, String)>,
    /// `(env_key, hashed_observation)` for every `# env-dep:` recorded by `rustc` in `.d`.
    /// Values are stored as `"unset"` or `"set:<blake3>"` so secrets never leak into manifests.
    #[serde(default)]
    env_deps: Vec<(String, String)>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct RustcDirectManifest {
    entries: Vec<RustcDirectEntry>,
}

/// Persisted bundle + Direct Mode manifest returned by [`RustcActionCache::store_prepared_with_manifest`]
/// for write-through replication to remote Layr peers.
#[derive(Clone, Debug)]
pub struct StoredRustcArtifacts {
    pub action_key: String,
    pub action_oid: ObjectId,
    pub action_payload: Vec<u8>,
    pub direct_key: String,
    pub manifest_oid: ObjectId,
    pub manifest_payload: Vec<u8>,
}

/// Content-addressed Rust compiler action cache backed by `ObjectPool` + `meta.sqlite`
/// `action_cache` (`rc:` output bundles and `rdm:` Direct Mode dep-info manifests).
pub struct RustcActionCache;

impl RustcActionCache {
    /// Multicall entry point: execute a `rustc` command with transparent artifact caching.
    pub fn exec_rustc(pool: &ObjectPool, db: &ProjectDb, args: &[String]) -> i32 {
        Self::exec_rustc_with_remote(pool, db, args, None)
    }

    /// Multicall entry point with optional peer read-through / write-through remote.
    pub fn exec_rustc_with_remote(
        pool: &ObjectPool,
        db: &ProjectDb,
        args: &[String],
        remote: Option<&dyn ActionCacheRemote>,
    ) -> i32 {
        match Self::exec_rustc_detailed_with_remote(pool, db, args, remote) {
            Ok(outcome) => outcome.exit_code(),
            Err(_) => {
                if args.is_empty() {
                    return 1;
                }
                run_passthrough(&args[0], &args[1..]).unwrap_or(1)
            }
        }
    }

    /// Detailed variant returning whether the command was a `Hit`, `Miss`, or `Passthrough`.
    pub fn exec_rustc_detailed(
        pool: &ObjectPool,
        db: &ProjectDb,
        args: &[String],
    ) -> Result<ActionExecOutcome> {
        Self::exec_rustc_detailed_with_remote(pool, db, args, None)
    }

    /// Phase 1 (daemon-safe): validate scope, hash root source + `--extern` deps, check Direct
    /// Mode dep-info manifest + local L1 / remote peer bundle without ever spawning `rustc` for
    /// compilation or mutating process-global cwd/env.
    pub fn lookup_in_ctx(
        pool: &ObjectPool,
        db: &ProjectDb,
        args: &[String],
        ctx: &RustcExecCtx,
        remote: Option<&dyn ActionCacheRemote>,
    ) -> Result<RustcLookupOutcome> {
        if args.is_empty() {
            bail!("empty rustc invocation");
        }
        if ctx.has_non_utf8_env || !ctx.full_env_captured {
            let _ = bump_counter(db, CounterKind::Passthrough);
            return Ok(RustcLookupOutcome::Passthrough);
        }
        let compiler = &args[0];
        let compiler_args = &args[1..];

        let Some(parsed) = parse_cacheable_rustc(compiler, compiler_args, &ctx.cwd) else {
            let _ = bump_counter(db, CounterKind::Passthrough);
            return Ok(RustcLookupOutcome::Passthrough);
        };

        let abs_input = resolve_under(&ctx.cwd, &parsed.input_file);
        let Ok(root_source_hash) = hash_file_blake3_cached(&abs_input) else {
            let _ = bump_counter(db, CounterKind::Passthrough);
            return Ok(RustcLookupOutcome::Passthrough);
        };

        // Hash every `--extern <name>=<path>` upstream dependency; passthrough if any is missing.
        let mut extern_digests = Vec::with_capacity(parsed.extern_files.len());
        for (spec, path_str) in &parsed.extern_files {
            let abs_ext = resolve_under(&ctx.cwd, Path::new(path_str));
            if !abs_ext.is_file() {
                let _ = bump_counter(db, CounterKind::Passthrough);
                return Ok(RustcLookupOutcome::Passthrough);
            }
            let Ok(digest) = hash_file_blake3_cached(&abs_ext) else {
                let _ = bump_counter(db, CounterKind::Passthrough);
                return Ok(RustcLookupOutcome::Passthrough);
            };
            extern_digests.push((spec.clone(), path_str.clone(), digest));
        }

        let Some(version) = rustc_version_fingerprint(db, compiler, &ctx.cwd, &ctx.env) else {
            let _ = bump_counter(db, CounterKind::Passthrough);
            return Ok(RustcLookupOutcome::Passthrough);
        };

        let direct_key = compute_direct_key(
            &version,
            &parsed,
            &root_source_hash,
            &extern_digests,
            ctx,
        );

        // Direct Mode fast path: verify transitive `.d` inputs -> restore bundle with ZERO rustc spawn.
        if let Some((key, object_id)) =
            try_direct_mode_hit(pool, db, &parsed, &direct_key, ctx, remote)?
        {
            return Ok(RustcLookupOutcome::Hit { key, object_id });
        }

        Ok(RustcLookupOutcome::Miss(PreparedRustcMiss {
            direct_key,
            cwd: ctx.cwd.clone(),
            crate_name: parsed.crate_name,
            extra_filename: parsed.extra_filename,
            input_file: parsed.input_file,
            output_base_dir: parsed.output_base_dir,
            explicit_output_file: parsed.explicit_output_file,
            explicit_dep_file: parsed.explicit_dep_file,
            explicit_emit_files: parsed.explicit_emit_files,
            emit_kinds: parsed.emit_kinds,
            crate_types: parsed.crate_types,
            is_test: parsed.is_test,
        }))
    }

    /// Phase 2 (daemon-safe): after a successful `rustc` miss, parse the emitted `.d` dep-info
    /// file, bundle all crate output files (`LRC1`) into `ObjectPool` + `action_cache`
    /// (`rc:<action_key>`), and store/update the `RustcDirectManifest` (`rdm:<direct_key>`).
    /// Returns `Some((action_key, object_id, payload))` for backward compatibility.
    pub fn store_prepared(
        pool: &ObjectPool,
        db: &ProjectDb,
        prepared: &PreparedRustcMiss,
    ) -> Result<Option<(String, ObjectId, Vec<u8>)>> {
        Ok(Self::store_prepared_with_manifest(pool, db, prepared)?
            .map(|a| (a.action_key, a.action_oid, a.action_payload)))
    }

    /// Phase 2 (daemon-safe) returning both the `rc:<action_key>` output bundle and the updated
    /// `rdm:<direct_key>` Direct Mode manifest so remote peers can serve cold ephemeral runners.
    pub fn store_prepared_with_manifest(
        pool: &ObjectPool,
        db: &ProjectDb,
        prepared: &PreparedRustcMiss,
    ) -> Result<Option<StoredRustcArtifacts>> {
        let _ = bump_counter(db, CounterKind::Miss);

        let abs_base = resolve_under(&prepared.cwd, &prepared.output_base_dir);
        let stem = format!("{}{}", prepared.crate_name, prepared.extra_filename);

        // Locate emitted `.d` dep-info file. Without dep-info we cannot soundly verify transitive
        // `.rs` / `include_str!` / `include_bytes!` inputs, so decline to cache.
        let Some(dep_path) = find_emitted_dep_file(prepared, &abs_base, &stem) else {
            return Ok(None);
        };
        let Ok(dep_text) = fs::read_to_string(&dep_path) else {
            return Ok(None);
        };

        let Some(parsed_dep_info) = parse_rustc_dep_info(&dep_text) else {
            // Malformed or conflicting `# env-dep:` in `.d` -> decline caching soundly.
            return Ok(None);
        };
        let mut dep_map: BTreeMap<String, String> = BTreeMap::new();

        // Always include the root input file as well as every transitive dep reported in `.d`.
        // Keep the resolved (non-canonicalized) path so a retargeted symlink invalidates on lookup.
        let abs_root = resolve_under(&prepared.cwd, &prepared.input_file);
        let Ok(root_hex) = hash_file_blake3_cached(&abs_root) else {
            return Ok(None);
        };
        dep_map.insert(abs_root.to_string_lossy().to_string(), root_hex);

        for dep in &parsed_dep_info.files {
            let abs_dep = resolve_under(&prepared.cwd, Path::new(dep));
            let key_str = abs_dep.to_string_lossy().to_string();
            if dep_map.contains_key(&key_str) {
                continue;
            }
            let Ok(digest) = hash_file_blake3_cached(&abs_dep) else {
                // Missing or unreadable dep listed by rustc -> refuse to store an unsound entry.
                return Ok(None);
            };
            dep_map.insert(key_str, digest);
        }

        let deps: Vec<(String, String)> = dep_map.into_iter().collect();
        let env_deps: Vec<(String, String)> = parsed_dep_info
            .env_deps
            .into_iter()
            .map(|(k, v)| (k, env_dep_digest(v.as_deref())))
            .collect();
        let action_key = compute_action_key(&prepared.direct_key, &deps, &env_deps);

        // Collect all produced output files matching the crate stem / explicit targets.
        let bundle_files = collect_output_bundle_files(prepared, &abs_base, &stem)?;
        if bundle_files.is_empty() {
            return Ok(None);
        }

        let payload = encode_bundle(&bundle_files);
        let oid = pool.put_blob(&payload)?;
        upsert_action_row(db, &action_key, &oid, payload.len() as i64)?;

        let (manifest_oid, manifest_payload) =
            store_direct_manifest(pool, db, &prepared.direct_key, &action_key, deps, env_deps)?;

        Ok(Some(StoredRustcArtifacts {
            action_key,
            action_oid: oid,
            action_payload: payload,
            direct_key: prepared.direct_key.clone(),
            manifest_oid,
            manifest_payload,
        }))
    }

    /// Record a remote write-through error in persisted counters (used by async daemon uploader).
    pub fn record_remote_error(db: &ProjectDb) {
        let _ = bump_counter(db, CounterKind::RemoteError);
    }

    /// Detailed variant with optional peer read-through / write-through remote.
    pub fn exec_rustc_detailed_with_remote(
        pool: &ObjectPool,
        db: &ProjectDb,
        args: &[String],
        remote: Option<&dyn ActionCacheRemote>,
    ) -> Result<ActionExecOutcome> {
        if args.is_empty() {
            bail!("empty rustc invocation");
        }
        let compiler = &args[0];
        let compiler_args = &args[1..];
        let ctx = RustcExecCtx::from_current_process();

        match Self::lookup_in_ctx(pool, db, args, &ctx, remote)? {
            RustcLookupOutcome::Hit { key, object_id } => {
                Ok(ActionExecOutcome::Hit { key, object_id })
            }
            RustcLookupOutcome::Passthrough => {
                let code = run_passthrough(compiler, compiler_args)?;
                Ok(ActionExecOutcome::Passthrough { exit_code: code })
            }
            RustcLookupOutcome::Miss(prepared) => {
                let exit_code = run_passthrough(compiler, compiler_args)?;
                if exit_code != 0 {
                    let _ = bump_counter(db, CounterKind::Miss);
                    return Ok(ActionExecOutcome::Miss {
                        key: prepared.direct_key,
                        object_id: ObjectId::ZERO,
                        exit_code,
                    });
                }
                match Self::store_prepared_with_manifest(pool, db, &prepared)? {
                    Some(stored) => {
                        if let Some(rem) = remote {
                            // Replicate output bundle first, then Direct Mode manifest so readers
                            // fetching `rdm:` always find the referenced `rc:` bundle on the peer.
                            let bundle_ok = rem.put_action(
                                &stored.action_key,
                                &stored.action_oid,
                                &stored.action_payload,
                            );
                            let manifest_ok = if bundle_ok {
                                rem.put_action(
                                    &stored.direct_key,
                                    &stored.manifest_oid,
                                    &stored.manifest_payload,
                                )
                            } else {
                                false
                            };
                            if !bundle_ok || !manifest_ok {
                                Self::record_remote_error(db);
                            }
                        }
                        Ok(ActionExecOutcome::Miss {
                            key: stored.action_key,
                            object_id: stored.action_oid,
                            exit_code: 0,
                        })
                    }
                    None => Ok(ActionExecOutcome::Miss {
                        key: prepared.direct_key,
                        object_id: ObjectId::ZERO,
                        exit_code: 0,
                    }),
                }
            }
        }
    }

    /// Read `rustc` action cache hit/miss/passthrough counters and stored `rc:%` entry totals.
    pub fn stats(db: &ProjectDb) -> Result<RustcCacheStats> {
        let counters = read_counters(db);
        let (stored_entries, stored_bytes) = db.read(|conn| {
            let mut stmt = conn.prepare(
                "SELECT COUNT(*), COALESCE(SUM(bytes), 0) FROM action_cache WHERE key LIKE 'rc:%'",
            )?;
            let row = stmt.query_row([], |r| {
                let c: i64 = r.get(0)?;
                let b: i64 = r.get(1)?;
                Ok((c.max(0) as usize, b.max(0) as u64))
            })?;
            Ok(row)
        })?;
        Ok(RustcCacheStats {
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
        write_counters(db, &PersistedRustcCounters::default())
    }
}

// =============================================================================
// Command parsing & key calculation
// =============================================================================

#[derive(Debug)]
struct ParsedRustc {
    crate_name: String,
    extra_filename: String,
    input_file: PathBuf,
    input_spelling: String,
    output_base_dir: PathBuf,
    explicit_output_file: Option<PathBuf>,
    explicit_dep_file: Option<PathBuf>,
    explicit_emit_files: Vec<PathBuf>,
    emit_kinds: Vec<String>,
    crate_types: Vec<String>,
    is_test: bool,
    canonical_args: Vec<String>,
    /// `(extern_spec, path_str)` for every `--extern <spec>=<path>`.
    extern_files: Vec<(String, String)>,
}

fn resolve_under(cwd: &Path, p: &Path) -> PathBuf {
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        cwd.join(p)
    }
}

fn is_supported_rustc_binary(compiler: &str) -> bool {
    let base = Path::new(compiler)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let base = base.strip_suffix(".exe").unwrap_or(&base);
    base == "rustc" || base.starts_with("rustc-") || base.starts_with("rustc_")
}

fn rustc_flag_takes_separate_arg(flag: &str) -> bool {
    matches!(
        flag,
        "--cfg"
            | "--check-cfg"
            | "-L"
            | "-l"
            | "--crate-type"
            | "--crate-name"
            | "--edition"
            | "--emit"
            | "-o"
            | "--out-dir"
            | "--target"
            | "-A"
            | "--allow"
            | "-W"
            | "--warn"
            | "--force-warn"
            | "-D"
            | "--deny"
            | "-F"
            | "--forbid"
            | "--cap-lints"
            | "-C"
            | "--codegen"
            | "-Z"
            | "--extern"
            | "--sysroot"
            | "--error-format"
            | "--json"
            | "--color"
            | "--diagnostic-width"
            | "--remap-path-prefix"
            | "--remap-path-scope"
            | "--env-set"
            | "--extern-html-root-url"
    )
}

fn is_disallowed_codegen_opt(opt: &str) -> bool {
    opt == "incremental"
        || opt.starts_with("incremental=")
        || opt == "help"
        || opt == "save-temps"
        || opt.starts_with("save-temps=")
        || opt.starts_with("profile-generate")
        || opt.starts_with("profile-use")
        || opt == "instrument-coverage"
        || opt.starts_with("instrument-coverage=")
}

fn parse_emit_value(
    val: &str,
    emit_kinds: &mut Vec<String>,
    explicit_dep_file: &mut Option<PathBuf>,
    explicit_emit_files: &mut Vec<PathBuf>,
) -> bool {
    let mut saw_any = false;
    for part in val.split(',') {
        if part.is_empty() {
            continue;
        }
        saw_any = true;
        let (kind, opt_path) = match part.split_once('=') {
            Some((k, p)) => (k, Some(p)),
            None => (part, None),
        };
        if !matches!(kind, "link" | "metadata" | "dep-info") {
            return false;
        }
        if !emit_kinds.iter().any(|k| k == kind) {
            emit_kinds.push(kind.to_string());
        }
        if let Some(p) = opt_path {
            if p.is_empty() {
                return false;
            }
            let pb = PathBuf::from(p);
            if kind == "dep-info" {
                *explicit_dep_file = Some(pb.clone());
            }
            explicit_emit_files.push(pb);
        }
    }
    saw_any
}

fn parse_cacheable_rustc(compiler: &str, args: &[String], cwd: &Path) -> Option<ParsedRustc> {
    if !is_supported_rustc_binary(compiler) {
        return None;
    }
    // Leading `+toolchain` selector is handled by rustup proxies -> pass through cleanly.
    if args.first().is_some_and(|a| a.starts_with('+')) {
        return None;
    }

    let mut crate_name: Option<String> = None;
    let mut extra_filename = String::new();
    let mut out_dir: Option<PathBuf> = None;
    let mut explicit_output_file: Option<PathBuf> = None;
    let mut explicit_dep_file: Option<PathBuf> = None;
    let mut explicit_emit_files: Vec<PathBuf> = Vec::new();
    let mut emit_kinds: Vec<String> = Vec::new();
    let mut crate_types: Vec<String> = Vec::new();
    let mut is_test = false;
    let mut inputs: Vec<(PathBuf, String)> = Vec::new();
    let mut canonical_args: Vec<String> = Vec::new();
    let mut extern_files: Vec<(String, String)> = Vec::new();

    let mut i = 0usize;
    let mut after_double_dash = false;
    while i < args.len() {
        let a = &args[i];

        if after_double_dash {
            if a == "-" {
                return None;
            }
            inputs.push((PathBuf::from(a), a.clone()));
            i += 1;
            continue;
        }

        if a == "--" {
            after_double_dash = true;
            i += 1;
            continue;
        }

        // Non-cacheable probe / info / stdin / response-file invocations -> passthrough.
        if matches!(
            a.as_str(),
            "--print"
                | "-vV"
                | "-Vv"
                | "-V"
                | "--version"
                | "-h"
                | "--help"
                | "--explain"
                | "-"
        ) || a.starts_with("--print=")
            || a.starts_with("--explain=")
            || a.starts_with('@')
        {
            return None;
        }

        if a == "--test" {
            is_test = true;
            canonical_args.push(a.clone());
            i += 1;
            continue;
        }

        // `--crate-name <name>` / `--crate-name=<name>`
        if a == "--crate-name" {
            let next = args.get(i + 1)?;
            crate_name = Some(next.clone());
            canonical_args.push(a.clone());
            canonical_args.push(next.clone());
            i += 2;
            continue;
        }
        if let Some(val) = a.strip_prefix("--crate-name=") {
            crate_name = Some(val.to_string());
            canonical_args.push(a.clone());
            i += 1;
            continue;
        }

        // `--crate-type <types>` / `--crate-type=<types>`
        if a == "--crate-type" {
            let next = args.get(i + 1)?;
            for ct in next.split(',').filter(|s| !s.is_empty()) {
                crate_types.push(ct.to_string());
            }
            canonical_args.push(a.clone());
            canonical_args.push(next.clone());
            i += 2;
            continue;
        }
        if let Some(val) = a.strip_prefix("--crate-type=") {
            for ct in val.split(',').filter(|s| !s.is_empty()) {
                crate_types.push(ct.to_string());
            }
            canonical_args.push(a.clone());
            i += 1;
            continue;
        }

        // `--out-dir <dir>` / `--out-dir=<dir>`
        if a == "--out-dir" {
            let next = args.get(i + 1)?;
            out_dir = Some(PathBuf::from(next));
            canonical_args.push(a.clone());
            canonical_args.push(next.clone());
            i += 2;
            continue;
        }
        if let Some(val) = a.strip_prefix("--out-dir=") {
            out_dir = Some(PathBuf::from(val));
            canonical_args.push(a.clone());
            i += 1;
            continue;
        }

        // `-o <file>` / `-o<file>`
        if a == "-o" {
            let next = args.get(i + 1)?;
            explicit_output_file = Some(PathBuf::from(next));
            canonical_args.push(a.clone());
            canonical_args.push(next.clone());
            i += 2;
            continue;
        }
        if let Some(val) = a.strip_prefix("-o") {
            if !val.is_empty() {
                explicit_output_file = Some(PathBuf::from(val));
                canonical_args.push(a.clone());
                i += 1;
                continue;
            }
        }

        // `--emit <spec>` / `--emit=<spec>`
        if a == "--emit" {
            let next = args.get(i + 1)?;
            if !parse_emit_value(
                next,
                &mut emit_kinds,
                &mut explicit_dep_file,
                &mut explicit_emit_files,
            ) {
                return None;
            }
            canonical_args.push(a.clone());
            canonical_args.push(next.clone());
            i += 2;
            continue;
        }
        if let Some(val) = a.strip_prefix("--emit=") {
            if !parse_emit_value(
                val,
                &mut emit_kinds,
                &mut explicit_dep_file,
                &mut explicit_emit_files,
            ) {
                return None;
            }
            canonical_args.push(a.clone());
            i += 1;
            continue;
        }

        // `-C <opt>` / `-C<opt>` / `--codegen <opt>` / `--codegen=<opt>`
        if a == "-C" || a == "--codegen" {
            let next = args.get(i + 1)?;
            if is_disallowed_codegen_opt(next) {
                return None;
            }
            if let Some(ef) = next.strip_prefix("extra-filename=") {
                extra_filename = ef.to_string();
            }
            canonical_args.push(a.clone());
            canonical_args.push(next.clone());
            i += 2;
            continue;
        }
        if let Some(opt) = a.strip_prefix("-C") {
            if !opt.is_empty() {
                if is_disallowed_codegen_opt(opt) {
                    return None;
                }
                if let Some(ef) = opt.strip_prefix("extra-filename=") {
                    extra_filename = ef.to_string();
                }
                canonical_args.push(a.clone());
                i += 1;
                continue;
            }
        }
        if let Some(opt) = a.strip_prefix("--codegen=") {
            if is_disallowed_codegen_opt(opt) {
                return None;
            }
            if let Some(ef) = opt.strip_prefix("extra-filename=") {
                extra_filename = ef.to_string();
            }
            canonical_args.push(a.clone());
            i += 1;
            continue;
        }

        // `-Z <opt>` / `-Z<opt>`
        if a == "-Z" {
            let next = args.get(i + 1)?;
            if next == "help" || next.starts_with("incremental") {
                return None;
            }
            canonical_args.push(a.clone());
            canonical_args.push(next.clone());
            i += 2;
            continue;
        }
        if let Some(opt) = a.strip_prefix("-Z") {
            if !opt.is_empty() {
                if opt == "help" || opt.starts_with("incremental") {
                    return None;
                }
                canonical_args.push(a.clone());
                i += 1;
                continue;
            }
        }

        // `-W help`
        if a == "-W" || a == "--warn" {
            let next = args.get(i + 1)?;
            if next == "help" {
                return None;
            }
            canonical_args.push(a.clone());
            canonical_args.push(next.clone());
            i += 2;
            continue;
        }

        // `--extern <spec>[=<path>]` / `--extern=<spec>[=<path>]`
        if a == "--extern" {
            let next = args.get(i + 1)?;
            if let Some((spec, path_str)) = next.split_once('=') {
                extern_files.push((spec.to_string(), path_str.to_string()));
            }
            canonical_args.push(a.clone());
            canonical_args.push(next.clone());
            i += 2;
            continue;
        }
        if let Some(val) = a.strip_prefix("--extern=") {
            if let Some((spec, path_str)) = val.split_once('=') {
                extern_files.push((spec.to_string(), path_str.to_string()));
            }
            canonical_args.push(a.clone());
            i += 1;
            continue;
        }

        if rustc_flag_takes_separate_arg(a) {
            let next = args.get(i + 1)?;
            canonical_args.push(a.clone());
            canonical_args.push(next.clone());
            i += 2;
            continue;
        }

        if a.starts_with('-') {
            canonical_args.push(a.clone());
            i += 1;
            continue;
        }

        // Positional argument: candidate crate root source file.
        inputs.push((PathBuf::from(a), a.clone()));
        i += 1;
    }

    let crate_name = crate_name?;
    if crate_name.is_empty() {
        return None;
    }
    if emit_kinds.is_empty() {
        return None;
    }
    if is_test && out_dir.is_none() {
        return None;
    }
    if inputs.len() != 1 {
        return None;
    }
    let (input_file, input_spelling) = inputs.pop()?;
    if !resolve_under(cwd, &input_file).is_file() {
        return None;
    }

    // Require either `--out-dir` or `-o` (not both, to avoid ambiguous rustc output placement).
    let output_base_dir = match (&out_dir, &explicit_output_file) {
        (Some(dir), None) => dir.clone(),
        (None, Some(out_file)) => out_file
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from(".")),
        _ => return None,
    };

    // Ensure every explicit `--emit=<kind>=<path>` output stays inside `output_base_dir` so
    // the LRC1 bundle remains strictly sandboxed under `output_base_dir`.
    let abs_base = resolve_under(cwd, &output_base_dir);
    for ef in &explicit_emit_files {
        let abs_ef = resolve_under(cwd, ef);
        if abs_ef.strip_prefix(&abs_base).is_err() {
            return None;
        }
    }

    Some(ParsedRustc {
        crate_name,
        extra_filename,
        input_file,
        input_spelling,
        output_base_dir,
        explicit_output_file,
        explicit_dep_file,
        explicit_emit_files,
        emit_kinds,
        crate_types,
        is_test,
        canonical_args,
        extern_files,
    })
}

fn compute_direct_key(
    version: &str,
    parsed: &ParsedRustc,
    root_source_hash: &str,
    extern_digests: &[(String, String, String)],
    ctx: &RustcExecCtx,
) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"layr-rustc-direct-v2\0");
    hasher.update(version.as_bytes());
    hasher.update(b"\0cwd=");
    hasher.update(ctx.cwd.to_string_lossy().as_bytes());
    hasher.update(b"\0crate=");
    hasher.update(parsed.crate_name.as_bytes());
    hasher.update(b"\0src=");
    hasher.update(parsed.input_spelling.as_bytes());
    hasher.update(b"\0root_b3=");
    hasher.update(root_source_hash.as_bytes());
    hasher.update(b"\0");

    // Hash Cargo/Rust codegen env vars in deterministic BTreeMap order.
    for (k, v) in &ctx.env {
        if is_rustc_codegen_env_var(k) {
            hasher.update(b"env:");
            hasher.update(k.as_bytes());
            hasher.update(b"=");
            hasher.update(v.as_bytes());
            hasher.update(b"\0");
        }
    }

    for arg in &parsed.canonical_args {
        hasher.update(b"arg:");
        hasher.update(arg.as_bytes());
        hasher.update(b"\0");
    }

    for (spec, path_str, digest) in extern_digests {
        hasher.update(b"extern:");
        hasher.update(spec.as_bytes());
        hasher.update(b"=");
        hasher.update(path_str.as_bytes());
        hasher.update(b"@");
        hasher.update(digest.as_bytes());
        hasher.update(b"\0");
    }

    format!("rdm:{}", hex::encode(hasher.finalize().as_bytes()))
}

fn env_dep_digest(val: Option<&str>) -> String {
    match val {
        None => "unset".to_string(),
        Some(v) => format!("set:{}", hex::encode(blake3::hash(v.as_bytes()).as_bytes())),
    }
}

fn compute_action_key(
    direct_key: &str,
    deps: &[(String, String)],
    env_deps: &[(String, String)],
) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"layr-rustc-action-v2\0");
    hasher.update(direct_key.as_bytes());
    hasher.update(b"\0");
    for (path, digest) in deps {
        hasher.update(b"dep:");
        hasher.update(path.as_bytes());
        hasher.update(b"=");
        hasher.update(digest.as_bytes());
        hasher.update(b"\0");
    }
    for (key, digest) in env_deps {
        hasher.update(b"env-dep:");
        hasher.update(key.as_bytes());
        hasher.update(b"=");
        hasher.update(digest.as_bytes());
        hasher.update(b"\0");
    }
    format!("rc:{}", hex::encode(hasher.finalize().as_bytes()))
}

// =============================================================================
// Direct Mode manifest & `.d` dep-info parsing
// =============================================================================

struct ParsedDepInfo {
    files: Vec<String>,
    env_deps: BTreeMap<String, Option<String>>,
}

/// Unescape `rustc`'s `# env-dep:` escape sequences (`\\`, `\n`, `\r`).
/// Returns `None` on a trailing/unknown escape so malformed records decline caching.
fn unescape_rustc_env_dep(raw: &str) -> Option<String> {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next()? {
                '\\' => out.push('\\'),
                'n' => out.push('\n'),
                'r' => out.push('\r'),
                _ => return None,
            }
        } else {
            out.push(ch);
        }
    }
    Some(out)
}

/// Parse a `rustc` Makefile `.d` dep-info file into:
/// - deduplicated transitive input file paths (after joining `\` continuations), and
/// - `# env-dep:KEY` / `# env-dep:KEY=VAL` environment dependencies (parsed on physical lines
///   BEFORE joining Makefile continuations so trailing `\` in env values is preserved accurately).
/// Returns `None` if an `# env-dep:` record is malformed or conflicting.
fn parse_rustc_dep_info(text: &str) -> Option<ParsedDepInfo> {
    let mut env_deps: BTreeMap<String, Option<String>> = BTreeMap::new();
    let mut makefile_body = String::with_capacity(text.len());

    for raw_line in text.split('\n') {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if let Some(rest) = line.strip_prefix("# env-dep:") {
            let (raw_key, raw_val) = match rest.find('=') {
                Some(idx) => (&rest[..idx], Some(&rest[idx + 1..])),
                None => (rest, None),
            };
            let key = unescape_rustc_env_dep(raw_key)?;
            if key.is_empty() {
                return None;
            }
            let val = match raw_val {
                Some(v) => Some(unescape_rustc_env_dep(v)?),
                None => None,
            };
            if let Some(prev) = env_deps.get(&key) {
                if prev != &val {
                    return None;
                }
            } else {
                env_deps.insert(key, val);
            }
            continue;
        }
        makefile_body.push_str(line);
        makefile_body.push('\n');
    }

    let joined = makefile_body.replace("\\\n", " ");
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();

    for line in joined.lines() {
        let trimmed = line.trim_start();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let bytes = trimmed.as_bytes();
        let mut colon_idx = None;
        let mut i = 0usize;
        while i < bytes.len() {
            if bytes[i] == b'\\' {
                i += 2;
                continue;
            }
            if bytes[i] == b':' {
                // Skip Windows drive letter like `C:\...`.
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
            continue;
        };
        let rest = &trimmed[ci + 1..];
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
                    let tok = std::mem::take(&mut cur);
                    if seen.insert(tok.clone()) {
                        out.push(tok);
                    }
                }
            } else {
                cur.push(ch);
            }
        }
        if !cur.is_empty() && seen.insert(cur.clone()) {
            out.push(cur);
        }
    }

    Some(ParsedDepInfo {
        files: out,
        env_deps,
    })
}

fn find_emitted_dep_file(
    prepared: &PreparedRustcMiss,
    abs_base: &Path,
    stem: &str,
) -> Option<PathBuf> {
    if let Some(ref explicit) = prepared.explicit_dep_file {
        let p = resolve_under(&prepared.cwd, explicit);
        if p.is_file() {
            return Some(p);
        }
    }
    if let Some(ref out_file) = prepared.explicit_output_file {
        let mut p = resolve_under(&prepared.cwd, out_file);
        p.set_extension("d");
        if p.is_file() {
            return Some(p);
        }
    }
    let default_d = abs_base.join(format!("{stem}.d"));
    if default_d.is_file() {
        return Some(default_d);
    }
    None
}

fn matches_crate_output_filename(name: &str, stem: &str, is_bin_or_test: bool) -> bool {
    const EXTS: &[&str] = &[".rlib", ".rmeta", ".d", ".so", ".dylib", ".a", ".rlink"];
    let lib_stem = format!("lib{stem}");
    for ext in EXTS {
        if name.len() == stem.len() + ext.len()
            && name.starts_with(stem)
            && name.ends_with(ext)
        {
            return true;
        }
        if name.len() == lib_stem.len() + ext.len()
            && name.starts_with(&lib_stem)
            && name.ends_with(ext)
        {
            return true;
        }
    }
    if is_bin_or_test && (name == stem || name == format!("{stem}.exe")) {
        return true;
    }
    false
}

fn matches_dsym_dir_name(name: &str, stem: &str, explicit_out_name: Option<&str>) -> bool {
    let lib_stem = format!("lib{stem}");
    if name == format!("{stem}.dSYM") || name == format!("{lib_stem}.dylib.dSYM") {
        return true;
    }
    if let Some(exp) = explicit_out_name {
        if name == format!("{exp}.dSYM") {
            return true;
        }
    }
    false
}

fn collect_dir_recursive(
    base: &Path,
    dir: &Path,
    seen: &mut BTreeSet<String>,
    out: &mut Vec<BundleFile>,
) -> Result<()> {
    let mut entries: Vec<PathBuf> = fs::read_dir(dir)?
        .filter_map(|e| e.ok().map(|de| de.path()))
        .collect();
    entries.sort();
    for path in entries {
        let meta = fs::symlink_metadata(&path)?;
        if meta.file_type().is_dir() {
            collect_dir_recursive(base, &path, seen, out)?;
        } else if meta.file_type().is_file() {
            add_bundle_file(base, &path, seen, out)?;
        }
    }
    Ok(())
}

fn add_bundle_file(
    base: &Path,
    abs_path: &Path,
    seen: &mut BTreeSet<String>,
    out: &mut Vec<BundleFile>,
) -> Result<()> {
    let rel = abs_path
        .strip_prefix(base)
        .with_context(|| format!("output {} outside base {}", abs_path.display(), base.display()))?;
    let rel_str = normalize_rel_path(rel)?;
    if !seen.insert(rel_str.clone()) {
        return Ok(());
    }
    let bytes = fs::read(abs_path)
        .with_context(|| format!("read rustc output {}", abs_path.display()))?;
    let executable = is_file_executable(abs_path);
    out.push(BundleFile {
        rel_path: rel_str,
        executable,
        bytes,
    });
    Ok(())
}

fn collect_output_bundle_files(
    prepared: &PreparedRustcMiss,
    abs_base: &Path,
    stem: &str,
) -> Result<Vec<BundleFile>> {
    let is_bin_or_test = prepared.is_test
        || prepared.crate_types.is_empty()
        || prepared.crate_types.iter().any(|ct| ct == "bin");
    let explicit_out_name = prepared
        .explicit_output_file
        .as_ref()
        .and_then(|p| p.file_name())
        .and_then(|s| s.to_str());

    let mut seen = BTreeSet::new();
    let mut out = Vec::new();

    if abs_base.is_dir() {
        let mut dir_entries: Vec<PathBuf> = fs::read_dir(abs_base)?
            .filter_map(|e| e.ok().map(|de| de.path()))
            .collect();
        dir_entries.sort();
        for path in dir_entries {
            let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_file() {
                if matches_crate_output_filename(name, stem, is_bin_or_test) {
                    add_bundle_file(abs_base, &path, &mut seen, &mut out)?;
                }
            } else if meta.file_type().is_dir()
                && matches_dsym_dir_name(name, stem, explicit_out_name)
            {
                collect_dir_recursive(abs_base, &path, &mut seen, &mut out)?;
            }
        }
    }

    if let Some(ref explicit_out) = prepared.explicit_output_file {
        let abs_out = resolve_under(&prepared.cwd, explicit_out);
        if abs_out.is_file() {
            add_bundle_file(abs_base, &abs_out, &mut seen, &mut out)?;
        }
        let mut companion_d = abs_out;
        companion_d.set_extension("d");
        if companion_d.is_file() {
            add_bundle_file(abs_base, &companion_d, &mut seen, &mut out)?;
        }
    }

    for explicit_emit in &prepared.explicit_emit_files {
        let abs_ef = resolve_under(&prepared.cwd, explicit_emit);
        if abs_ef.is_file() {
            add_bundle_file(abs_base, &abs_ef, &mut seen, &mut out)?;
        }
    }

    out.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
    Ok(out)
}

fn store_direct_manifest(
    pool: &ObjectPool,
    db: &ProjectDb,
    direct_key: &str,
    action_key: &str,
    deps: Vec<(String, String)>,
    env_deps: Vec<(String, String)>,
) -> Result<(ObjectId, Vec<u8>)> {
    let mut manifest = lookup_action_oid(db, direct_key)?
        .and_then(|oid| pool.get_blob(&oid).ok())
        .and_then(|raw| serde_json::from_slice::<RustcDirectManifest>(&raw).ok())
        .unwrap_or_default();

    manifest.entries.retain(|e| e.action_key != action_key);
    manifest.entries.insert(
        0,
        RustcDirectEntry {
            action_key: action_key.to_string(),
            deps,
            env_deps,
        },
    );
    manifest.entries.truncate(MAX_MANIFEST_ENTRIES);

    let bytes = serde_json::to_vec(&manifest)?;
    let oid = pool.put_blob(&bytes)?;
    upsert_action_row(db, direct_key, &oid, bytes.len() as i64)?;
    Ok((oid, bytes))
}

fn try_match_manifest(
    pool: &ObjectPool,
    db: &ProjectDb,
    abs_base: &Path,
    direct_key: &str,
    manifest: &RustcDirectManifest,
    ctx: &RustcExecCtx,
    remote: Option<&dyn ActionCacheRemote>,
) -> Result<Option<(String, ObjectId)>> {
    for entry in &manifest.entries {
        let mut all_match = true;
        for (env_key, expected_digest) in &entry.env_deps {
            let actual_digest = env_dep_digest(lookup_client_env(&ctx.env, env_key));
            if &actual_digest != expected_digest {
                all_match = false;
                break;
            }
        }
        if !all_match {
            continue;
        }
        for (dep_path, expected_hex) in &entry.deps {
            let Ok(actual_hex) = hash_file_blake3_cached(Path::new(dep_path)) else {
                all_match = false;
                break;
            };
            if &actual_hex != expected_hex {
                all_match = false;
                break;
            }
        }
        if !all_match {
            continue;
        }

        // All transitive inputs verified! Resolve LRC1 output bundle locally or from remote peer.
        let key = entry.action_key.clone();
        if let Some(oid) = lookup_action_oid(db, &key)? {
            if let Ok(raw) = pool.get_blob(&oid) {
                if let Ok(files) = decode_bundle(&raw) {
                    restore_bundle_atomic(abs_base, &files)?;
                    let now = now_unix();
                    let _ = db.write(|tx| {
                        tx.execute(
                            "UPDATE action_cache SET last_used_at = ?1 WHERE key IN (?2, ?3)",
                            params![now, &key, direct_key],
                        )?;
                        Ok(())
                    });
                    let _ = bump_counter(db, CounterKind::Hit);
                    return Ok(Some((key, oid)));
                }
            }
        }

        if let Some(rem) = remote {
            match rem.get_action(&key) {
                RemoteActionGet::Hit(expected_oid, raw) => {
                    if let Ok(files) = decode_bundle(&raw) {
                        if let Ok(stored_oid) = pool.put_blob(&raw) {
                            if stored_oid == expected_oid {
                                restore_bundle_atomic(abs_base, &files)?;
                                upsert_action_row(db, &key, &stored_oid, raw.len() as i64)?;
                                let now = now_unix();
                                let _ = db.write(|tx| {
                                    tx.execute(
                                        "UPDATE action_cache SET last_used_at = ?1 WHERE key = ?2",
                                        params![now, direct_key],
                                    )?;
                                    Ok(())
                                });
                                let _ = bump_counter(db, CounterKind::RemoteHit);
                                return Ok(Some((key, stored_oid)));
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

        // Exact dep set matched this entry, so no other entry can match.
        break;
    }
    Ok(None)
}

fn try_direct_mode_hit(
    pool: &ObjectPool,
    db: &ProjectDb,
    parsed: &ParsedRustc,
    direct_key: &str,
    ctx: &RustcExecCtx,
    remote: Option<&dyn ActionCacheRemote>,
) -> Result<Option<(String, ObjectId)>> {
    let abs_base = resolve_under(&ctx.cwd, &parsed.output_base_dir);

    let local_oid = lookup_action_oid(db, direct_key)?;
    if let Some(manifest_oid) = local_oid {
        if let Ok(manifest_raw) = pool.get_blob(&manifest_oid) {
            if let Ok(manifest) = serde_json::from_slice::<RustcDirectManifest>(&manifest_raw) {
                if let Some(hit) =
                    try_match_manifest(pool, db, &abs_base, direct_key, &manifest, ctx, remote)?
                {
                    return Ok(Some(hit));
                }
            }
        }
    }

    // Read-through remote Direct Mode manifest (`rdm:<direct_key>`) so cold ephemeral CI runners
    // can discover and fetch compiled `rc:<action_key>` bundles pushed by sibling pods.
    if let Some(rem) = remote {
        match rem.get_action(direct_key) {
            RemoteActionGet::Hit(expected_oid, raw) => {
                if local_oid != Some(expected_oid) {
                    if let Ok(manifest) = serde_json::from_slice::<RustcDirectManifest>(&raw) {
                        if let Ok(stored_oid) = pool.put_blob(&raw) {
                            if stored_oid == expected_oid {
                                let _ = upsert_action_row(
                                    db,
                                    direct_key,
                                    &stored_oid,
                                    raw.len() as i64,
                                );
                                return try_match_manifest(
                                    pool,
                                    db,
                                    &abs_base,
                                    direct_key,
                                    &manifest,
                                    ctx,
                                    remote,
                                );
                            }
                        }
                    }
                    let _ = bump_counter(db, CounterKind::RemoteError);
                }
            }
            RemoteActionGet::Error => {
                let _ = bump_counter(db, CounterKind::RemoteError);
            }
            RemoteActionGet::Miss => {}
        }
    }

    Ok(None)
}

// =============================================================================
// LRC1 multi-file output bundle codec & atomic restoration
// =============================================================================

struct BundleFile {
    rel_path: String,
    executable: bool,
    bytes: Vec<u8>,
}

fn normalize_rel_path(rel: &Path) -> Result<String> {
    let mut parts = Vec::new();
    for comp in rel.components() {
        match comp {
            Component::Normal(s) => {
                let st = s
                    .to_str()
                    .ok_or_else(|| anyhow!("non-UTF-8 output path component"))?;
                if st.is_empty() || st.contains('\0') {
                    bail!("invalid output path component");
                }
                parts.push(st);
            }
            _ => bail!("disallowed path component in rustc bundle: {}", rel.display()),
        }
    }
    if parts.is_empty() {
        bail!("empty relative path in rustc bundle");
    }
    Ok(parts.join("/"))
}

fn validate_rel_path_str(rel_str: &str) -> Result<PathBuf> {
    if rel_str.is_empty() || rel_str.contains('\0') || rel_str.contains('\\') {
        bail!("invalid bundle entry path '{rel_str}'");
    }
    let mut pb = PathBuf::new();
    for part in rel_str.split('/') {
        if part.is_empty() || part == "." || part == ".." {
            bail!("unsafe bundle entry path '{rel_str}'");
        }
        pb.push(part);
    }
    Ok(pb)
}

fn encode_bundle(files: &[BundleFile]) -> Vec<u8> {
    let total_size: usize = 8
        + files
            .iter()
            .map(|f| 4 + f.rel_path.len() + 1 + 8 + f.bytes.len())
            .sum::<usize>();
    let mut out = Vec::with_capacity(total_size);
    out.extend_from_slice(BUNDLE_MAGIC);
    out.extend_from_slice(&(files.len() as u32).to_le_bytes());
    for f in files {
        let name_bytes = f.rel_path.as_bytes();
        out.extend_from_slice(&(name_bytes.len() as u32).to_le_bytes());
        out.extend_from_slice(name_bytes);
        out.push(if f.executable { 1 } else { 0 });
        out.extend_from_slice(&(f.bytes.len() as u64).to_le_bytes());
        out.extend_from_slice(&f.bytes);
    }
    out
}

fn decode_bundle(raw: &[u8]) -> Result<Vec<BundleFile>> {
    if raw.len() < 8 || &raw[..4] != BUNDLE_MAGIC {
        bail!("invalid rustc cache bundle magic");
    }
    let count = u32::from_le_bytes(raw[4..8].try_into()?) as usize;
    let mut offset = 8usize;
    let mut files = Vec::with_capacity(count.min(1024));
    for _ in 0..count {
        let name_len_end = offset
            .checked_add(4)
            .ok_or_else(|| anyhow!("bundle offset overflow"))?;
        if name_len_end > raw.len() {
            bail!("truncated rustc bundle name length");
        }
        let name_len = u32::from_le_bytes(raw[offset..name_len_end].try_into()?) as usize;
        offset = name_len_end;

        let name_end = offset
            .checked_add(name_len)
            .ok_or_else(|| anyhow!("bundle name length overflow"))?;
        if name_end > raw.len() {
            bail!("truncated rustc bundle name bytes");
        }
        let rel_path = std::str::from_utf8(&raw[offset..name_end])
            .context("invalid UTF-8 filename in rustc bundle")?
            .to_string();
        let _ = validate_rel_path_str(&rel_path)?;
        offset = name_end;

        let flags_end = offset
            .checked_add(9)
            .ok_or_else(|| anyhow!("bundle header overflow"))?;
        if flags_end > raw.len() {
            bail!("truncated rustc bundle entry header");
        }
        let executable = (raw[offset] & 1) != 0;
        let data_len =
            u64::from_le_bytes(raw[offset + 1..flags_end].try_into()?) as usize;
        offset = flags_end;

        let data_end = offset
            .checked_add(data_len)
            .ok_or_else(|| anyhow!("bundle data length overflow"))?;
        if data_end > raw.len() {
            bail!("truncated rustc bundle payload bytes");
        }
        let bytes = raw[offset..data_end].to_vec();
        offset = data_end;

        files.push(BundleFile {
            rel_path,
            executable,
            bytes,
        });
    }
    if offset != raw.len() {
        bail!("trailing bytes in rustc bundle");
    }
    Ok(files)
}

fn restore_bundle_atomic(abs_base: &Path, files: &[BundleFile]) -> Result<()> {
    for f in files {
        let rel = validate_rel_path_str(&f.rel_path)?;
        let dest = abs_base.join(rel);
        write_output_file_atomic(&dest, &f.bytes, f.executable)?;
    }
    Ok(())
}

fn is_file_executable(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(path)
            .map(|m| (m.permissions().mode() & 0o111) != 0)
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        false
    }
}

fn write_output_file_atomic(path: &Path, bytes: &[u8], executable: bool) -> Result<()> {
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
        ".{file_name}.layr-rustc.{}.{}.tmp",
        std::process::id(),
        seq
    ));
    fs::write(&tmp, bytes).with_context(|| format!("write temp {}", tmp.display()))?;
    #[cfg(unix)]
    if executable {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o755));
    }
    #[cfg(not(unix))]
    let _ = executable;
    if let Err(e) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("rename {} -> {}", tmp.display(), path.display()));
    }
    Ok(())
}

// =============================================================================
// Compiler fingerprinting (proxy-safe rustc -vV probing)
// =============================================================================

#[derive(Clone, Debug, Serialize, Deserialize)]
struct CachedRustcDigest {
    len: u64,
    mtime_secs: i64,
    mtime_nanos: u32,
    #[serde(default)]
    ctime_secs: i64,
    #[serde(default)]
    ctime_nanos: i64,
    blake3: String,
    #[serde(default)]
    version_output: Option<String>,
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

/// Positively identify a direct `rustc` toolchain binary eligible for `-vV` memoization.
/// Only returns `true` for native executables inside a positively known direct toolchain layout
/// (e.g. `.../toolchains/<toolchain>/bin/rustc`) with no sibling `rustup` binary. Proxies (even
/// copied without a sibling `rustup`) and wrapper scripts are ALWAYS probed live.
fn is_direct_rustc_binary(original_resolved: &Path, canon: &Path) -> bool {
    if !is_native_executable_binary(canon) {
        return false;
    }
    let name = canon
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if name != "rustc" && name != "rustc.exe" {
        return false;
    }
    for candidate in [original_resolved, canon] {
        if let Some(dir) = candidate.parent() {
            if dir.join("rustup").is_file() || dir.join("rustup.exe").is_file() {
                return false;
            }
        }
    }
    // Positive match: `<...>/toolchains/<tc>/bin/rustc` with a real sibling `../lib/rustlib`
    // directory (a copied rustup proxy placed into a fake `toolchains/*/bin/rustc` has no rustlib).
    let comps: Vec<String> = canon
        .components()
        .map(|c| c.as_os_str().to_string_lossy().to_ascii_lowercase())
        .collect();
    if comps.len() >= 4
        && comps[comps.len() - 2] == "bin"
        && comps[comps.len() - 4] == "toolchains"
        && canon
            .parent()
            .and_then(|bin| bin.parent())
            .is_some_and(|tc_root| tc_root.join("lib").join("rustlib").is_dir())
    {
        return true;
    }
    false
}

fn lookup_client_env<'a>(env: &'a BTreeMap<String, String>, key: &str) -> Option<&'a str> {
    #[cfg(windows)]
    {
        env.iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(key))
            .map(|(_, v)| v.as_str())
    }
    #[cfg(not(windows))]
    {
        env.get(key).map(String::as_str)
    }
}

/// Resolve `compiler` against the client's `cwd` and `PATH`, returning `(resolved_path, canonical_path)`.
/// Never falls back to the daemon's own `PATH` when `PATH` is absent from `env`.
fn resolve_rustc_on_client_path(
    compiler: &str,
    cwd: &Path,
    env: &BTreeMap<String, String>,
) -> Option<(PathBuf, PathBuf)> {
    let p = Path::new(compiler);
    if p.components().count() > 1 || p.is_absolute() {
        let abs = resolve_under(cwd, p);
        if abs.is_file() {
            let canon = fs::canonicalize(&abs).unwrap_or_else(|_| abs.clone());
            return Some((abs, canon));
        }
        return None;
    }
    let path_val = lookup_client_env(env, "PATH")?;
    for dir in std::env::split_paths(path_val) {
        let abs_dir = resolve_under(cwd, &dir);
        let cand = abs_dir.join(compiler);
        if cand.is_file() {
            let canon = fs::canonicalize(&cand).unwrap_or_else(|_| cand.clone());
            return Some((cand, canon));
        }
    }
    None
}

fn probe_rustc_version_live(
    resolved_exe: &Path,
    cwd: &Path,
    env: &BTreeMap<String, String>,
) -> Option<String> {
    let mut cmd = Command::new(resolved_exe);
    cmd.current_dir(cwd).env_clear().envs(env);
    let out = cmd.arg("-vV").output().ok()?;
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

/// Content-addressed `rustc` fingerprint (`blake3:<hex>\n<rustc -vV>`).
/// Positively identified direct toolchain binaries memoize their digest and `-vV` by
/// `(canon_path, size, mtime, ctime)` on trusted local filesystems outside the 1s racy window.
/// Rustup proxies and wrapper scripts are ALWAYS probed live with the client's exact `cwd` and
/// `env`, AND still include the executable's BLAKE3 digest so editing a wrapper script invalidates
/// cached outputs (#461 Case 1).
fn rustc_version_fingerprint(
    db: &ProjectDb,
    compiler: &str,
    cwd: &Path,
    env: &BTreeMap<String, String>,
) -> Option<String> {
    static MEM_CACHE: OnceLock<RwLock<HashMap<String, CachedRustcDigest>>> = OnceLock::new();
    let mem_cache = MEM_CACHE.get_or_init(|| RwLock::new(HashMap::new()));

    let (resolved_exe, canon) = resolve_rustc_on_client_path(compiler, cwd, env)?;
    let exe_file = fs::File::open(&canon).ok()?;
    let meta = exe_file.metadata().ok()?;
    let st = file_stat_key(&meta);
    let now = now_unix();
    let is_direct = is_direct_rustc_binary(&resolved_exe, &canon);
    let safe_to_memo = is_direct
        && stat_is_outside_racy_window(&st, now)
        && dev_has_trusted_ctime(st.dev, &exe_file);

    // Non-direct executables (rustup proxy, shell wrappers, symlinks): always probe live with
    // the client's exact cwd + env, and include BOTH the resolved path and content digest so
    // editing a wrapper script OR having two byte-identical wrappers in different directories
    // with adjacent configs never collide.
    if !is_direct {
        let combined = probe_rustc_version_live(&resolved_exe, cwd, env)?;
        let digest = hash_file_blake3_cached(&canon).ok()?;
        return Some(format!(
            "path:{}\ncanon:{}\nblake3:{digest}\n{combined}",
            resolved_exe.display(),
            canon.display()
        ));
    }

    let path_key = canon.to_string_lossy().to_string();
    let stat_matches = |entry: &CachedRustcDigest| {
        entry.len == st.size
            && entry.mtime_secs == st.mtime_secs
            && entry.mtime_nanos == st.mtime_nanos
            && entry.ctime_secs == st.ctime_secs
            && entry.ctime_nanos == st.ctime_nanos
    };

    if safe_to_memo {
        if let Ok(guard) = mem_cache.read() {
            if let Some(entry) = guard.get(&path_key) {
                if stat_matches(entry) {
                    if let Some(ref ver) = entry.version_output {
                        return Some(format!("blake3:{}\n{ver}", entry.blake3));
                    }
                }
            }
        }
    }

    let cache_path = db.path().with_file_name(RUSTC_DIGESTS_FILE_NAME);
    let mut map: BTreeMap<String, CachedRustcDigest> = fs::read_to_string(&cache_path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();

    if safe_to_memo {
        if let Some(entry) = map.get(&path_key).cloned() {
            if stat_matches(&entry) {
                if let Some(ref cached_ver) = entry.version_output {
                    if let Ok(mut guard) = mem_cache.write() {
                        guard.insert(path_key, entry.clone());
                    }
                    return Some(format!("blake3:{}\n{cached_ver}", entry.blake3));
                }
            }
        }
    }

    let combined = probe_rustc_version_live(&resolved_exe, cwd, env)?;
    let identity = match hash_file_blake3(&canon) {
        Ok(digest) => {
            if safe_to_memo {
                let entry = CachedRustcDigest {
                    len: st.size,
                    mtime_secs: st.mtime_secs,
                    mtime_nanos: st.mtime_nanos,
                    ctime_secs: st.ctime_secs,
                    ctime_nanos: st.ctime_nanos,
                    blake3: digest.clone(),
                    version_output: Some(combined.clone()),
                };
                map.insert(path_key.clone(), entry.clone());
                persist_digest_map(&cache_path, &map);
                if let Ok(mut guard) = mem_cache.write() {
                    guard.insert(path_key, entry);
                }
            }
            format!("blake3:{digest}")
        }
        Err(_) => format!("{}|{}|{}", canon.display(), st.size, st.mtime_secs),
    };
    Some(format!("{identity}\n{combined}"))
}

fn persist_digest_map(cache_path: &Path, map: &BTreeMap<String, CachedRustcDigest>) {
    if let Ok(bytes) = serde_json::to_vec(map) {
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = cache_path.with_extension(format!("tmp.{}.{seq}", std::process::id()));
        if fs::write(&tmp, bytes).is_ok() {
            let _ = fs::rename(&tmp, cache_path);
        }
    }
}

// =============================================================================
// SQLite helpers, subprocess passthrough & persisted hit/miss counters
// =============================================================================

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

fn run_passthrough(compiler: &str, args: &[String]) -> Result<i32> {
    let status = Command::new(compiler)
        .args(args)
        .status()
        .with_context(|| format!("exec rustc '{compiler}'"))?;
    Ok(status.code().unwrap_or(1))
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

fn read_counters(db: &ProjectDb) -> PersistedRustcCounters {
    let path = stats_file_path(db);
    fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn write_counters(db: &ProjectDb, c: &PersistedRustcCounters) -> Result<()> {
    let lock = STATS_LOCK.get_or_init(|| Mutex::new(()));
    let _guard = lock.lock().map_err(|_| anyhow!("rustc stats lock poisoned"))?;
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
    let _guard = lock.lock().map_err(|_| anyhow!("rustc stats lock poisoned"))?;
    let path = stats_file_path(db);
    let mut c: PersistedRustcCounters = fs::read_to_string(&path)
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
