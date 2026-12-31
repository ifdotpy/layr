//! Seed `layr-cc` action cache (`cc:` + `dm:` Direct Mode) directly from existing warm
//! `.o` objects in a Ninja/GN out-dir or `compile_commands.json` without recompiling.

use super::{
    ActionExecCtx, DirectStoreOutcome, ParsedCompile, PreparedCompileMiss, action_row_bytes, bin_stem_lower, clang,
    compiler_version_fingerprint, compute_action_key, compute_direct_key, contains_time_macro, effective_action_cache_budget,
    encode_artifact, env_action_cache_max_bytes, is_direct_uncacheable, is_supported_cc_binary, load_valid_manifest,
    parse_cacheable_compile, parse_makefile_deps, prune_action_budget, run_preprocessor, store_direct_manifest,
};
use crate::cache_common::{lookup_action_oid, resolve_under, upsert_action_row};
use anyhow::{Context, Result, bail};
use layr_core::ProjectDb;
use layr_objects::ObjectPool;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// One compilation database record (`compile_commands.json` or `ninja -t compdb`).
#[derive(Clone, Debug, Deserialize)]
pub struct CompDbEntry {
    pub directory: String,
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub arguments: Option<Vec<String>>,
    #[serde(default)]
    pub file: Option<String>,
    #[serde(default)]
    pub output: Option<String>,
}

/// Options controlling `seed_compdb` execution.
#[derive(Clone, Debug)]
pub struct SeedOptions {
    pub jobs: Option<usize>,
    pub limit: Option<usize>,
    pub env: BTreeMap<String, String>,
}

impl Default for SeedOptions {
    fn default() -> Self {
        Self { jobs: None, limit: None, env: ActionExecCtx::from_current_process().env }
    }
}

/// Summary counts returned by `layr cache seed-cc`.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct SeedReport {
    pub total: usize,
    pub seeded: usize,
    pub already_cached: usize,
    pub skipped_stale: usize,
    pub skipped_passthrough: usize,
    pub passthrough_reasons: BTreeMap<String, usize>,
    pub elapsed_ms: u64,
}

#[derive(Debug)]
enum EntryOutcome {
    Seeded,
    AlreadyCached,
    SkippedStale,
    SkippedPassthrough(String),
}

enum WorkItem {
    MissingOutput,
    Compile { dir: PathBuf, out: Option<String>, argv: Vec<String> },
}

struct NinjaDepsEntry {
    recorded_mtime: SystemTime,
    whole_sec: bool,
    deps: Vec<String>,
}

impl NinjaDepsEntry {
    fn matches_mtime(&self, obj_mtime: SystemTime) -> bool {
        if self.whole_sec {
            obj_mtime.duration_since(UNIX_EPOCH).ok().map(|d| d.as_secs())
                == self.recorded_mtime.duration_since(UNIX_EPOCH).ok().map(|d| d.as_secs())
        } else {
            obj_mtime == self.recorded_mtime
        }
    }
}

#[derive(Default)]
struct NinjaDepsMap(HashMap<String, NinjaDepsEntry>);

impl NinjaDepsMap {
    fn load(dir: &Path) -> Self {
        fs::read(dir.join(".ninja_deps")).ok().and_then(|raw| Self::parse(&raw)).unwrap_or_default()
    }

    fn parse(raw: &[u8]) -> Option<Self> {
        if raw.len() < 16 || &raw[..12] != b"# ninjadeps\n" {
            return None;
        }
        let version = u32::from_le_bytes(raw[12..16].try_into().ok()?);
        if version != 3 && version != 4 {
            return None;
        }
        let (mut nodes, mut by_out, mut pos) = (Vec::<String>::new(), HashMap::<u32, (SystemTime, Vec<u32>)>::new(), 16usize);
        while pos + 4 <= raw.len() {
            let header = u32::from_le_bytes(raw[pos..pos + 4].try_into().ok()?);
            pos += 4;
            let (is_deps, size) = ((header & 0x8000_0000) != 0, (header & 0x7fff_ffff) as usize);
            if size == 0 || size % 4 != 0 || pos + size > raw.len() {
                break;
            }
            let payload = &raw[pos..pos + size];
            pos += size;
            if !is_deps {
                let checksum = u32::from_le_bytes(payload[size - 4..].try_into().ok()?);
                if checksum != !(nodes.len() as u32) {
                    break;
                }
                let Ok(s) = std::str::from_utf8(&payload[..size - 4]) else { break };
                nodes.push(s.trim_end_matches('\0').to_string());
            } else {
                let (hdr_words, words) = (if version == 4 { 3 } else { 2 }, size / 4);
                if words < hdr_words {
                    break;
                }
                let word = |idx: usize| u32::from_le_bytes(payload[idx * 4..(idx + 1) * 4].try_into().unwrap());
                let out_id = word(0);
                let mtime = if version == 4 {
                    UNIX_EPOCH.checked_add(Duration::from_nanos((word(1) as u64) | ((word(2) as u64) << 32)))?
                } else {
                    UNIX_EPOCH.checked_add(Duration::from_secs(word(1) as u64))?
                };
                by_out.insert(out_id, (mtime, (hdr_words..words).map(word).collect()));
            }
        }
        let mut map = HashMap::with_capacity(by_out.len());
        for (out_id, (recorded_mtime, dep_ids)) in by_out {
            let Some(out_path) = nodes.get(out_id as usize) else { continue };
            let Some(deps) = dep_ids.into_iter().map(|id| nodes.get(id as usize).cloned()).collect::<Option<Vec<_>>>() else {
                continue;
            };
            map.insert(norm_rel(out_path), NinjaDepsEntry { recorded_mtime, whole_sec: version == 3, deps });
        }
        Some(Self(map))
    }

    fn get(&self, output: &Path) -> Option<&NinjaDepsEntry> {
        self.0.get(&norm_rel(&output.to_string_lossy()))
    }
}

fn norm_rel(mut s: &str) -> String {
    while let Some(rest) = s.strip_prefix("./") {
        s = rest;
    }
    s.to_string()
}

/// Split a POSIX shell command string from `compile_commands.json` into argv tokens.
pub fn split_shell_command(cmd: &str) -> Option<Vec<String>> {
    let (mut out, mut cur, mut in_token, mut chars) = (Vec::new(), String::new(), false, cmd.chars().peekable());
    while let Some(ch) = chars.next() {
        match ch {
            ' ' | '\t' | '\n' | '\r' if in_token => {
                out.push(std::mem::take(&mut cur));
                in_token = false;
            }
            ' ' | '\t' | '\n' | '\r' => {}
            '\'' => {
                in_token = true;
                loop {
                    match chars.next()? {
                        '\'' => break,
                        c => cur.push(c),
                    }
                }
            }
            '"' => {
                in_token = true;
                loop {
                    match chars.next()? {
                        '"' => break,
                        '\\' => match chars.peek().copied() {
                            Some(esc @ ('"' | '\\' | '$' | '`')) => {
                                chars.next();
                                cur.push(esc);
                            }
                            Some('\n') => {
                                chars.next();
                            }
                            _ => cur.push('\\'),
                        },
                        c => cur.push(c),
                    }
                }
            }
            '\\' => {
                in_token = true;
                match chars.next() {
                    Some('\n') => {}
                    Some(c) => cur.push(c),
                    None => cur.push('\\'),
                }
            }
            c => {
                in_token = true;
                cur.push(c);
            }
        }
    }
    if in_token {
        out.push(cur);
    }
    Some(out)
}

fn is_cc_wrapper(stem: &str) -> bool {
    matches!(stem, "layr-cc" | "sccache" | "ccache")
}

/// Strip leading compiler cache wrapper tokens (`layr-cc`, `sccache`, `ccache`, `layr cache cc --`).
pub fn strip_compiler_wrappers(mut argv: &[String]) -> &[String] {
    loop {
        if argv.len() >= 5 && bin_stem_lower(&argv[0]) == "layr" && argv[1] == "cache" && argv[2] == "cc" && argv[3] == "--" {
            argv = &argv[4..];
        } else if argv.first().is_some_and(|f| is_cc_wrapper(&bin_stem_lower(f))) {
            argv = &argv[1..];
        } else {
            return argv;
        }
    }
}

/// Resolve the Ninja binary for `--ninja-dir` (prefers Chromium's `third_party/ninja/ninja`).
pub fn resolve_ninja_binary(ninja_dir: &Path, explicit: Option<&Path>) -> PathBuf {
    if let Some(p) = explicit {
        return p.to_path_buf();
    }
    if let Some(bundled) = ninja_dir.parent().and_then(Path::parent).map(|p| p.join("third_party/ninja/ninja"))
        && bundled.is_file()
    {
        return bundled;
    }
    PathBuf::from("ninja")
}

/// Extract compilation database entries from a Ninja build directory via `ninja -t compdb`.
pub fn load_compdb_from_ninja(ninja_dir: &Path, ninja_bin: Option<&Path>) -> Result<Vec<CompDbEntry>> {
    if !ninja_dir.is_dir() {
        bail!("ninja build directory does not exist: {}", ninja_dir.display());
    }
    let bin = resolve_ninja_binary(ninja_dir, ninja_bin);
    let out = layr_objects::fsutil::user_exec_cmd(&bin)
        .arg("-C")
        .arg(ninja_dir)
        .args(["-t", "compdb"])
        .output()
        .with_context(|| format!("run {} -C {} -t compdb", bin.display(), ninja_dir.display()))?;
    if !out.status.success() {
        bail!("ninja -t compdb failed ({}): {}", out.status, String::from_utf8_lossy(&out.stderr).trim());
    }
    serde_json::from_slice(&out.stdout).with_context(|| format!("parse ninja -t compdb JSON from {}", ninja_dir.display()))
}

/// Read compilation database entries from a `compile_commands.json` file.
pub fn load_compdb_from_file(path: &Path) -> Result<Vec<CompDbEntry>> {
    let raw = fs::read(path).with_context(|| format!("read compdb {}", path.display()))?;
    serde_json::from_slice(&raw).with_context(|| format!("parse compdb JSON {}", path.display()))
}

/// Seed `pool` + `db` from a Ninja build directory.
pub fn seed_from_ninja_dir(
    pool: &ObjectPool,
    db: &ProjectDb,
    ninja_dir: &Path,
    ninja_bin: Option<&Path>,
    opts: &SeedOptions,
) -> Result<SeedReport> {
    seed_compdb(pool, db, &load_compdb_from_ninja(ninja_dir, ninja_bin)?, opts)
}

/// Seed `pool` + `db` from a `compile_commands.json` file.
pub fn seed_from_compdb_file(pool: &ObjectPool, db: &ProjectDb, compdb_path: &Path, opts: &SeedOptions) -> Result<SeedReport> {
    seed_compdb(pool, db, &load_compdb_from_file(compdb_path)?, opts)
}

fn fast_starts_with_cc(cmd: &str) -> bool {
    let mut toks = cmd.split_ascii_whitespace().peekable();
    loop {
        let Some(&first) = toks.peek() else { return false };
        let clean = first.trim_matches(|c| c == '"' || c == '\'');
        if bin_stem_lower(clean) == "layr" {
            let mut look = toks.clone();
            if look.next().is_some() && look.next() == Some("cache") && look.next() == Some("cc") && look.next() == Some("--") {
                toks = look;
                continue;
            }
        }
        if is_cc_wrapper(&bin_stem_lower(clean)) {
            toks.next();
            continue;
        }
        return first.starts_with(['"', '\'']) || is_supported_cc_binary(clean);
    }
}

fn classify_entry(entry: &CompDbEntry, canon_dirs: &HashMap<&str, PathBuf>) -> Option<WorkItem> {
    let dir = canon_dirs.get(entry.directory.as_str())?;
    let missing_out = entry.output.as_deref().is_some_and(|out| !resolve_under(dir, Path::new(out)).is_file());
    let compile_item = |argv: &[String]| {
        let argv = strip_compiler_wrappers(argv);
        let (compiler, args) = argv.split_first()?;
        if !is_supported_cc_binary(compiler) || !args.iter().any(|a| a == "-c") {
            return None;
        }
        Some(if missing_out {
            WorkItem::MissingOutput
        } else {
            WorkItem::Compile { dir: dir.clone(), out: entry.output.clone(), argv: argv.to_vec() }
        })
    };
    if let Some(args) = &entry.arguments
        && !args.is_empty()
    {
        return compile_item(args);
    }
    let cmd = entry.command.as_deref()?.trim();
    if cmd.is_empty() || !cmd.contains("-c") || !fast_starts_with_cc(cmd) {
        return None;
    }
    // Skip full shell-word splitting for unbuilt Ninja edges whose `.o` is absent on disk.
    if missing_out && !cmd.starts_with(['"', '\'']) && cmd.split_ascii_whitespace().any(|t| t == "-c") {
        return Some(WorkItem::MissingOutput);
    }
    compile_item(&split_shell_command(cmd)?)
}

/// Seed `layr-cc` action cache (`cc:` + `dm:`) from compilation database entries without recompiling.
pub fn seed_compdb(pool: &ObjectPool, db: &ProjectDb, entries: &[CompDbEntry], opts: &SeedOptions) -> Result<SeedReport> {
    let started = Instant::now();
    let mut canon_dirs: HashMap<&str, PathBuf> = HashMap::new();
    for entry in entries {
        canon_dirs.entry(entry.directory.as_str()).or_insert_with(|| {
            let raw = PathBuf::from(&entry.directory);
            fs::canonicalize(&raw).unwrap_or(raw)
        });
    }

    let run_pipeline = || -> Vec<EntryOutcome> {
        let mut work: Vec<WorkItem> = entries.par_iter().filter_map(|e| classify_entry(e, &canon_dirs)).collect();
        if let Some(lim) = opts.limit {
            let (mut built, mut keep) = (0usize, 0usize);
            for item in &work {
                keep += 1;
                if matches!(item, WorkItem::Compile { .. }) {
                    built += 1;
                    if built >= lim {
                        break;
                    }
                }
            }
            work.truncate(keep);
        }
        let mut ninja_deps: HashMap<PathBuf, NinjaDepsMap> = HashMap::new();
        for item in &work {
            if let WorkItem::Compile { dir, .. } = item {
                ninja_deps.entry(dir.clone()).or_insert_with(|| NinjaDepsMap::load(dir));
            }
        }
        let version_memo: Mutex<HashMap<(String, PathBuf), Option<String>>> = Mutex::new(HashMap::new());
        work.par_iter()
            .map(|item| match item {
                WorkItem::MissingOutput => EntryOutcome::SkippedStale,
                WorkItem::Compile { dir, out, argv } => {
                    seed_one(pool, db, dir, out.as_deref(), argv, &opts.env, &ninja_deps, &version_memo)
                }
            })
            .collect()
    };
    let outcomes = if let Some(jobs) = opts.jobs
        && jobs > 0
    {
        rayon::ThreadPoolBuilder::new().num_threads(jobs).build()?.install(run_pipeline)
    } else {
        run_pipeline()
    };

    let mut report = SeedReport { total: outcomes.len(), ..SeedReport::default() };
    for outcome in outcomes {
        match outcome {
            EntryOutcome::Seeded => report.seeded += 1,
            EntryOutcome::AlreadyCached => report.already_cached += 1,
            EntryOutcome::SkippedStale => report.skipped_stale += 1,
            EntryOutcome::SkippedPassthrough(reason) => {
                report.skipped_passthrough += 1;
                *report.passthrough_reasons.entry(reason).or_default() += 1;
            }
        }
    }
    report.elapsed_ms = started.elapsed().as_millis() as u64;
    Ok(report)
}

fn all_deps_not_newer(cwd: &Path, deps: &[String], obj_mtime: SystemTime) -> bool {
    deps.iter().all(|dep| {
        fs::metadata(resolve_under(cwd, Path::new(dep)))
            .ok()
            .filter(|m| m.is_file())
            .and_then(|m| m.modified().ok())
            .is_some_and(|t| t <= obj_mtime)
    })
}

fn check_object_fresh(cwd: &Path, parsed: &ParsedCompile, ninja_deps: &HashMap<PathBuf, NinjaDepsMap>) -> Option<SystemTime> {
    let obj_meta = fs::metadata(resolve_under(cwd, &parsed.output_file)).ok()?;
    if !obj_meta.is_file() {
        return None;
    }
    let obj_mtime = obj_meta.modified().ok()?;
    if fs::metadata(resolve_under(cwd, &parsed.input_file)).ok()?.modified().ok()? > obj_mtime {
        return None;
    }
    if let Some(dep_rel) = &parsed.dep_file {
        let abs_dep = resolve_under(cwd, dep_rel);
        if abs_dep.is_file() {
            let deps = parse_makefile_deps(&fs::read_to_string(&abs_dep).ok()?);
            if deps.is_empty() || !all_deps_not_newer(cwd, &deps, obj_mtime) {
                return None;
            }
        } else {
            let entry = ninja_deps.get(cwd).and_then(|m| m.get(&parsed.output_file))?;
            if !entry.matches_mtime(obj_mtime) || !all_deps_not_newer(cwd, &entry.deps, obj_mtime) {
                return None;
            }
        }
    }
    Some(obj_mtime)
}

fn artifact_cached(pool: &ObjectPool, db: &ProjectDb, action_key: &str) -> bool {
    lookup_action_oid(db, action_key).ok().flatten().is_some_and(|oid| pool.has_blob(&oid))
}

fn direct_manifest_valid_and_cached(pool: &ObjectPool, db: &ProjectDb, direct_key: &str) -> bool {
    load_valid_manifest(pool, db, direct_key).ok().flatten().is_some_and(|m| artifact_cached(pool, db, &m.action_key))
}

fn memoized_compiler_version(
    db: &ProjectDb,
    compiler: &str,
    cwd: &Path,
    env: &BTreeMap<String, String>,
    memo: &Mutex<HashMap<(String, PathBuf), Option<String>>>,
) -> Option<String> {
    let key = (compiler.to_string(), cwd.to_path_buf());
    if let Ok(guard) = memo.lock()
        && let Some(cached) = guard.get(&key)
    {
        return cached.clone();
    }
    let probed = compiler_version_fingerprint(db, compiler, cwd, env);
    if let Ok(mut guard) = memo.lock() {
        guard.insert(key, probed.clone());
    }
    probed
}

fn extract_output_arg(args: &[String]) -> Option<&str> {
    let i = args.iter().position(|a| a.starts_with("-o"))?;
    match &args[i][2..] {
        "" => args.get(i + 1).map(String::as_str),
        joined => Some(joined),
    }
}

#[allow(clippy::too_many_arguments)]
fn seed_one(
    pool: &ObjectPool,
    db: &ProjectDb,
    cwd: &Path,
    entry_output: Option<&str>,
    argv: &[String],
    env: &BTreeMap<String, String>,
    ninja_deps: &HashMap<PathBuf, NinjaDepsMap>,
    version_memo: &Mutex<HashMap<(String, PathBuf), Option<String>>>,
) -> EntryOutcome {
    let (compiler, compiler_args) = (&argv[0], &argv[1..]);
    if let Some(out) = entry_output.or_else(|| extract_output_arg(compiler_args))
        && !resolve_under(cwd, Path::new(out)).is_file()
    {
        return EntryOutcome::SkippedStale;
    }
    let parsed = match parse_cacheable_compile(db, compiler, compiler_args, cwd) {
        Ok(p) => p,
        Err(reasons) => return EntryOutcome::SkippedPassthrough(reasons.join("; ")),
    };
    let Some(obj_mtime) = check_object_fresh(cwd, &parsed, ninja_deps) else { return EntryOutcome::SkippedStale };
    let Ok(raw_source) = fs::read(resolve_under(cwd, &parsed.input_file)) else { return EntryOutcome::SkippedStale };
    if contains_time_macro(&raw_source) {
        return EntryOutcome::SkippedPassthrough("source uses __DATE__, __TIME__ or __TIMESTAMP__".into());
    }
    let ctx = ActionExecCtx {
        cwd: cwd.to_path_buf(),
        env: env.clone(),
        disable_direct: false,
        action_cache_max_bytes: env_action_cache_max_bytes(),
    };
    let Some(ver) = memoized_compiler_version(db, compiler, cwd, env, version_memo) else {
        return EntryOutcome::SkippedPassthrough("compiler --version failed".into());
    };
    let version = format!("{compiler}\0{ver}");
    let trace_eligible = parsed.direct_allowed && clang::supported(&parsed.canonical_args);
    let direct = parsed.allows_direct_mode();
    let source_hash = blake3::hash(&raw_source);
    let direct_key = compute_direct_key(&version, &parsed, &source_hash, &ctx);
    if direct && direct_manifest_valid_and_cached(pool, db, &direct_key) {
        return EntryOutcome::AlreadyCached;
    }

    let Some(pp) = run_preprocessor(compiler, &parsed, &ctx, trace_eligible) else {
        return EntryOutcome::SkippedPassthrough("preprocessor failed".into());
    };
    if !all_deps_not_newer(cwd, &pp.dependencies, obj_mtime) {
        return EntryOutcome::SkippedStale;
    }
    let Some(action_key) = compute_action_key(&version, &parsed, &pp, &source_hash, &ctx) else {
        return EntryOutcome::SkippedPassthrough("dependency list unreadable".into());
    };
    let prepared = PreparedCompileMiss::new(parsed, pp, &ctx, action_key, direct_key, &source_hash, direct);
    let cc_already = artifact_cached(pool, db, &prepared.action_key);
    let dm_needed = prepared.search_trace.is_some()
        && !is_direct_uncacheable(&prepared.direct_key, &prepared.action_key)
        && !direct_manifest_valid_and_cached(pool, db, &prepared.direct_key);
    if cc_already && !dm_needed {
        return EntryOutcome::AlreadyCached;
    }

    let cap = effective_action_cache_budget(db, cwd, ctx.action_cache_max_bytes);
    let obj_len = if !cc_already {
        let abs_output = resolve_under(cwd, &prepared.output_file);
        let Ok(obj_bytes) = fs::read(&abs_output) else { return EntryOutcome::SkippedStale };
        if fs::metadata(&abs_output).and_then(|m| m.modified()).ok() != Some(obj_mtime) {
            return EntryOutcome::SkippedStale;
        }
        let payload = encode_artifact(&obj_bytes);
        let len = payload.len() as u64;
        if cap.is_some_and(|c| len > c) {
            prune_action_budget(db, cap, &[]);
            return EntryOutcome::SkippedPassthrough("artifact exceeds action cache budget".into());
        }
        let Ok(oid) = pool.put_blob(&payload) else {
            return EntryOutcome::SkippedPassthrough("failed to store object blob".into());
        };
        if upsert_action_row(db, &prepared.action_key, &oid, len as i64).is_err() {
            return EntryOutcome::SkippedPassthrough("failed to record action cache row".into());
        }
        len
    } else {
        action_row_bytes(db, &prepared.action_key)
    };
    let dm_stored =
        if dm_needed { store_direct_manifest(pool, db, &prepared, cap).map_or(0, DirectStoreOutcome::stored_bytes) } else { 0 };
    if cc_already && dm_stored == 0 {
        return EntryOutcome::AlreadyCached;
    }
    prune_action_budget(db, cap, &[(&prepared.action_key, obj_len), (&prepared.direct_key, dm_stored)]);
    EntryOutcome::Seeded
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::ActionCache;
    use layr_core::Repo;
    use std::process::Command;

    fn has_clang() -> bool {
        Command::new("clang++").arg("--version").output().is_ok_and(|o| o.status.success())
    }

    fn build_ninja_deps_v4(paths: &[&str], out_id: u32, mtime_ns: u64, dep_ids: &[u32]) -> Vec<u8> {
        let mut buf = Vec::new();
        buf.extend_from_slice(b"# ninjadeps\n");
        buf.extend_from_slice(&4u32.to_le_bytes());
        for (idx, p) in paths.iter().enumerate() {
            let mut rec = p.as_bytes().to_vec();
            let pad = 4 - (rec.len() % 4);
            rec.resize(rec.len() + pad, 0);
            rec.extend_from_slice(&(!(idx as u32)).to_le_bytes());
            buf.extend_from_slice(&(rec.len() as u32).to_le_bytes());
            buf.extend_from_slice(&rec);
        }
        let words = 3 + dep_ids.len();
        let hdr = 0x8000_0000u32 | ((words * 4) as u32);
        buf.extend_from_slice(&hdr.to_le_bytes());
        buf.extend_from_slice(&out_id.to_le_bytes());
        buf.extend_from_slice(&(mtime_ns as u32).to_le_bytes());
        buf.extend_from_slice(&((mtime_ns >> 32) as u32).to_le_bytes());
        for &d in dep_ids {
            buf.extend_from_slice(&d.to_le_bytes());
        }
        buf
    }

    #[test]
    fn shell_split_and_wrapper_stripping() {
        let cmd = r#"sccache ../../bin/clang++ -DVER=\"1.2\" -Werror=\#pragma -fmodule-name="//base:base" -c a.cc -o a.o"#;
        let toks = split_shell_command(cmd).unwrap();
        assert_eq!(toks[0], "sccache");
        assert_eq!(toks[2], r#"-DVER="1.2""#);
        assert_eq!(toks[3], "-Werror=#pragma");
        assert_eq!(toks[4], "-fmodule-name=//base:base");
        assert_eq!(strip_compiler_wrappers(&toks)[0], "../../bin/clang++");
        let layr_cc: Vec<String> =
            ["/usr/local/bin/layr-cc", "clang++", "-c", "a.cc", "-o", "a.o"].into_iter().map(String::from).collect();
        assert_eq!(strip_compiler_wrappers(&layr_cc)[0], "clang++");
        let layr_sub: Vec<String> =
            ["layr", "cache", "cc", "--", "clang++", "-c", "a.cc", "-o", "a.o"].into_iter().map(String::from).collect();
        assert_eq!(strip_compiler_wrappers(&layr_sub)[0], "clang++");
        assert!(split_shell_command(r#"clang++ "unterminated"#).is_none());
    }

    #[test]
    fn seed_cc_migrates_sccache_layr_cc_and_ninja_deps_and_fails_closed_on_stale_objects() {
        if !has_clang() {
            return;
        }
        let root = std::env::temp_dir().join(format!("layr-seed-cc-{}", rand::random::<u64>()));
        let repo = Repo::init(root.join("home"), "seedproj").unwrap();
        let build = root.join("out");
        fs::create_dir_all(&build).unwrap();
        fs::write(build.join("a.h"), "#define K 42\n").unwrap();
        fs::write(build.join("a.cc"), "#include \"a.h\"\nint a() { return K; }\n").unwrap();
        fs::write(build.join("b.cc"), "int b() { return 7; }\n").unwrap();
        fs::write(build.join("stale.cc"), "int s() { return 1; }\n").unwrap();
        for (src, obj, dep) in [("a.cc", "a.o", "a.o.d"), ("b.cc", "b.o", "b.o.d"), ("stale.cc", "stale.o", "stale.o.d")] {
            assert!(
                Command::new("clang++")
                    .current_dir(&build)
                    .args(["-MMD", "-MF", dep, "-O2", "-c", src, "-o", obj])
                    .status()
                    .unwrap()
                    .success()
            );
        }
        let past = SystemTime::now() - Duration::from_secs(60);
        let stale_f = fs::File::open(build.join("stale.o")).unwrap();
        layr_objects::fsutil::set_mtime(&stale_f, past).unwrap();
        fs::remove_file(build.join("b.o.d")).unwrap();

        let dir_s = build.to_string_lossy().to_string();
        let mk = |cmd: &str, f: &str, o: &str| CompDbEntry {
            directory: dir_s.clone(),
            command: Some(cmd.into()),
            arguments: None,
            file: Some(f.into()),
            output: Some(o.into()),
        };
        let entries = vec![
            mk("sccache clang++ -MMD -MF a.o.d -O2 -c a.cc -o a.o", "a.cc", "a.o"),
            mk("layr-cc clang++ -MMD -MF b.o.d -O2 -c b.cc -o b.o", "b.cc", "b.o"),
            mk("clang++ -MMD -MF stale.o.d -O2 -c stale.cc -o stale.o", "stale.cc", "stale.o"),
            mk("clang++ -O2 -c missing.cc -o missing.o", "missing.cc", "missing.o"),
            mk("clang++ -funknown-seed-flag -c a.cc -o a.o", "a.cc", "a.o"),
        ];

        let opts = SeedOptions { jobs: Some(2), ..SeedOptions::default() };
        let rep = seed_compdb(&repo.pool, &repo.db, &entries, &opts).unwrap();
        assert_eq!((rep.total, rep.seeded, rep.already_cached, rep.skipped_stale, rep.skipped_passthrough), (5, 1, 0, 3, 1));

        // Second run reports already_cached for a.o
        let rep2 = seed_compdb(&repo.pool, &repo.db, &entries[..1], &opts).unwrap();
        assert_eq!((rep2.seeded, rep2.already_cached), (0, 1));

        // `.ninja_deps` v4 allows seeding b.o even after Ninja deleted b.o.d!
        let b_ns =
            fs::metadata(build.join("b.o")).unwrap().modified().unwrap().duration_since(UNIX_EPOCH).unwrap().as_nanos() as u64;
        fs::write(build.join(".ninja_deps"), build_ninja_deps_v4(&["b.o", "b.cc"], 0, b_ns, &[1])).unwrap();
        let rep_nd = seed_compdb(&repo.pool, &repo.db, &entries[1..2], &opts).unwrap();
        assert_eq!((rep_nd.seeded, rep_nd.skipped_stale), (1, 0));

        // Header newer than .o fails closed as skipped_stale.
        fs::write(build.join("hdr.h"), "#define H 1\n").unwrap();
        fs::write(build.join("hdr.cc"), "#include \"hdr.h\"\nint h() { return H; }\n").unwrap();
        assert!(
            Command::new("clang++")
                .current_dir(&build)
                .args(["-MMD", "-MF", "hdr.o.d", "-O2", "-c", "hdr.cc", "-o", "hdr.o"])
                .status()
                .unwrap()
                .success()
        );
        let hf = fs::File::open(build.join("hdr.h")).unwrap();
        layr_objects::fsutil::set_mtime(&hf, SystemTime::now() + Duration::from_secs(60)).unwrap();
        let rep_hdr =
            seed_compdb(&repo.pool, &repo.db, &[mk("clang++ -MMD -MF hdr.o.d -O2 -c hdr.cc -o hdr.o", "hdr.cc", "hdr.o")], &opts)
                .unwrap();
        assert_eq!((rep_hdr.seeded, rep_hdr.skipped_stale), (0, 1));

        // Delete a.o and verify layr-cc gets an instant Direct Mode hit even with a mutated PATH!
        let orig_obj = fs::read(build.join("a.o")).unwrap();
        fs::remove_file(build.join("a.o")).unwrap();
        let mut ctx = ActionExecCtx { cwd: fs::canonicalize(&build).unwrap(), ..ActionExecCtx::from_current_process() };
        let orig_path = ctx.env.get("PATH").cloned().unwrap_or_else(|| "/usr/bin:/bin".into());
        ctx.env.insert("PATH".into(), format!("/mutated/path/dir:{orig_path}"));
        let argv: Vec<String> =
            ["clang++", "-MMD", "-MF", "a.o.d", "-O2", "-c", "a.cc", "-o", "a.o"].into_iter().map(String::from).collect();
        ActionCache::zero_stats(&repo.db).unwrap();
        match ActionCache::lookup_in_ctx(&repo.pool, &repo.db, &argv, &ctx, None).unwrap() {
            crate::ActionLookupOutcome::Hit { .. } => {}
            other => panic!("expected Direct Mode hit from seeded cache, got {other:?}"),
        }
        assert_eq!(fs::read(build.join("a.o")).unwrap(), orig_obj);
        assert_eq!(ActionCache::stats(&repo.db).unwrap().direct_hits, 1);

        // P3-16: seeding a TU with an uncacheable header (__DATE__) reports Seeded once, then AlreadyCached.
        fs::write(build.join("date.h"), "static const char kDate[] = __DATE__;\n").unwrap();
        fs::write(build.join("date.cc"), "#include \"date.h\"\nconst char *d() { return kDate; }\n").unwrap();
        assert!(
            Command::new("clang++")
                .current_dir(&build)
                .args(["-MMD", "-MF", "date.o.d", "-O2", "-c", "date.cc", "-o", "date.o"])
                .status()
                .unwrap()
                .success()
        );
        let date_entry = [mk("clang++ -MMD -MF date.o.d -O2 -c date.cc -o date.o", "date.cc", "date.o")];
        let rep_d1 = seed_compdb(&repo.pool, &repo.db, &date_entry, &opts).unwrap();
        assert_eq!((rep_d1.seeded, rep_d1.already_cached), (1, 0));
        let rep_d2 = seed_compdb(&repo.pool, &repo.db, &date_entry, &opts).unwrap();
        assert_eq!((rep_d2.seeded, rep_d2.already_cached), (0, 1));

        let _ = fs::remove_dir_all(&root);
    }
}
