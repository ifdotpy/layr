//! Seed `layr-cc` action cache (`cc:` + `dm:` Direct Mode) directly from existing warm
//! `.o` objects in a Ninja/GN out-dir or `compile_commands.json` without recompiling.

use super::*;
use crate::cache_common::{lookup_action_oid, resolve_under};
use DirectPrep::*;
use EntryOutcome::*;
use WorkItem::*;
use anyhow::{Context, Result, bail};
use layr_core::ProjectDb;
use layr_objects::{
    ObjectPool,
    fsutil::{FileStatKey, user_exec_cmd},
};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashMap},
    fs::{canonicalize, metadata, read, read_to_string},
    mem::take,
    path::{Path, PathBuf},
    str::from_utf8,
    sync::Mutex,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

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
        let secs = |t: SystemTime| t.duration_since(UNIX_EPOCH).ok().map(|d| d.as_secs());
        if self.whole_sec { secs(obj_mtime) == secs(self.recorded_mtime) } else { obj_mtime == self.recorded_mtime }
    }
}

#[derive(Default)]
struct NinjaDepsMap(HashMap<String, NinjaDepsEntry>);

impl NinjaDepsMap {
    fn load(dir: &Path) -> Self {
        read(dir.join(".ninja_deps")).ok().and_then(|raw| Self::parse(&raw)).unwrap_or_default()
    }

    fn parse(raw: &[u8]) -> Option<Self> {
        let u32_at = |b: &[u8], i: usize| u32::from_le_bytes(b[i..i + 4].try_into().unwrap());
        if raw.len() < 16 || &raw[..12] != b"# ninjadeps\n" {
            return None;
        }
        let version = u32_at(raw, 12);
        if version != 3 && version != 4 {
            return None;
        }
        let (mut nodes, mut by_out, mut pos) = (Vec::new(), HashMap::new(), 16);
        while pos + 4 <= raw.len() {
            let header = u32_at(raw, pos);
            pos += 4;
            let (is_deps, size) = ((header & 0x8000_0000) != 0, (header & 0x7fff_ffff) as usize);
            if size == 0 || size % 4 != 0 || pos + size > raw.len() {
                break;
            }
            let payload = &raw[pos..pos + size];
            pos += size;
            if !is_deps {
                if u32_at(payload, size - 4) != !(nodes.len() as u32) {
                    break;
                }
                let Ok(s) = from_utf8(&payload[..size - 4]) else { break };
                nodes.push(s.trim_end_matches('\0').to_string());
            } else {
                let (hdr_words, words) = (if version == 4 { 3 } else { 2 }, size / 4);
                if words < hdr_words {
                    break;
                }
                let word = |idx| u32_at(payload, idx * 4);
                let out_id = word(0);
                let mtime = UNIX_EPOCH.checked_add(if version == 4 {
                    Duration::from_nanos((word(1) as u64) | ((word(2) as u64) << 32))
                } else {
                    Duration::from_secs(word(1) as u64)
                })?;
                by_out.insert(out_id, (mtime, (hdr_words..words).map(word).collect::<Vec<_>>()));
            }
        }
        let map = by_out
            .into_iter()
            .filter_map(|(out_id, (recorded_mtime, dep_ids))| {
                let out_path = nodes.get(out_id as usize)?;
                let deps = dep_ids.into_iter().map(|id| nodes.get(id as usize).cloned()).collect::<Option<Vec<_>>>()?;
                Some((norm_rel(out_path), NinjaDepsEntry { recorded_mtime, whole_sec: version == 3, deps }))
            })
            .collect();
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

fn is_win_path(tok: &str) -> bool {
    tok.starts_with("\\\\")
        || (tok.len() >= 3
            && tok.as_bytes()[0].is_ascii_alphabetic()
            && tok.as_bytes()[1] == b':'
            && matches!(tok.as_bytes()[2], b'\\' | b'/'))
}

fn looks_windows_cmd(cmd: &str) -> bool {
    let t = cmd.trim_start();
    if let Some((q, _)) = t.strip_prefix('"').and_then(|r| r.split_once('"'))
        && !is_cc_wrapper(&bin_stem_lower(q))
    {
        return is_win_path(q);
    }
    let mut it = t.split_ascii_whitespace();
    while let Some(first) = it.next() {
        let clean = first.trim_matches('"');
        if bin_stem_lower(clean) == "layr" && it.clone().take(3).eq(["cache", "cc", "--"]) {
            it.nth(2);
        } else if !is_cc_wrapper(&bin_stem_lower(clean)) {
            return is_win_path(clean);
        }
    }
    false
}

/// Split a Windows command line following `CommandLineToArgvW` backslash/quote rules.
fn split_windows_command(cmd: &str) -> Option<Vec<String>> {
    let (mut out, mut cur, mut in_tok, mut in_quote, mut ch) = (vec![], String::new(), false, false, cmd.chars().peekable());
    while let Some(c) = ch.next() {
        match c {
            ' ' | '\t' | '\n' | '\r' if !in_quote => {
                if in_tok {
                    out.push(take(&mut cur));
                    in_tok = false;
                }
            }
            '\\' => {
                in_tok = true;
                let mut n = 1usize;
                while ch.peek() == Some(&'\\') {
                    ch.next();
                    n += 1;
                }
                if ch.peek() == Some(&'"') {
                    cur.extend(std::iter::repeat_n('\\', n / 2));
                    if n % 2 == 1 {
                        ch.next();
                        cur.push('"');
                    }
                } else {
                    cur.extend(std::iter::repeat_n('\\', n));
                }
            }
            '"' => {
                in_tok = true;
                if in_quote && ch.peek() == Some(&'"') {
                    ch.next();
                    cur.push('"');
                } else {
                    in_quote = !in_quote;
                }
            }
            x => {
                in_tok = true;
                cur.push(x);
            }
        }
    }
    if in_quote {
        return None;
    }
    if in_tok {
        out.push(cur);
    }
    Some(out)
}

/// Split a shell command string from `compile_commands.json` into argv tokens.
/// Uses `CommandLineToArgvW` rules on Windows or for Windows `clang-cl` commands.
pub fn split_shell_command(cmd: &str) -> Option<Vec<String>> {
    if cfg!(windows) || looks_windows_cmd(cmd) {
        return split_windows_command(cmd);
    }
    let (mut out, mut cur, mut in_tok, mut ch) = (vec![], String::new(), false, cmd.chars().peekable());
    while let Some(c) = ch.next() {
        if matches!(c, ' ' | '\t' | '\n' | '\r') {
            if in_tok {
                out.push(take(&mut cur));
                in_tok = false;
            }
        } else {
            in_tok = true;
            match c {
                '\'' => loop {
                    match ch.next()? {
                        '\'' => break,
                        x => cur.push(x),
                    }
                },
                '"' => loop {
                    match ch.next()? {
                        '"' => break,
                        '\\' => match ch.peek().copied() {
                            Some(e @ ('"' | '\\' | '$' | '`')) => {
                                ch.next();
                                cur.push(e);
                            }
                            Some('\n') => _ = ch.next(),
                            _ => cur.push('\\'),
                        },
                        x => cur.push(x),
                    }
                },
                '\\' => match ch.next() {
                    Some('\n') => {}
                    Some(x) => cur.push(x),
                    None => cur.push('\\'),
                },
                x => cur.push(x),
            }
        }
    }
    if in_tok {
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
        if argv.len() >= 5 && bin_stem_lower(&argv[0]) == "layr" && argv[1..4] == ["cache", "cc", "--"] {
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
    #[expect(clippy::disallowed_methods)]
    let out = user_exec_cmd(&bin)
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
    let raw = read(path).with_context(|| format!("read compdb {}", path.display()))?;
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
    let mut toks = cmd.split_ascii_whitespace();
    while let Some(first) = toks.next() {
        let clean = first.trim_matches(|c| c == '"' || c == '\'');
        if bin_stem_lower(clean) == "layr" && toks.clone().take(3).eq(["cache", "cc", "--"]) {
            toks.nth(2);
            continue;
        }
        if !is_cc_wrapper(&bin_stem_lower(clean)) {
            return first.starts_with(['"', '\'']) || is_supported_cc_binary(clean);
        }
    }
    false
}

fn classify_entry(entry: &CompDbEntry, canon_dirs: &HashMap<&str, PathBuf>) -> Option<WorkItem> {
    let dir = canon_dirs.get(entry.directory.as_str())?;
    let missing_out = entry.output.as_deref().is_some_and(|out| !resolve_under(dir, Path::new(out)).is_file());
    let compile_item = |argv: &[String]| {
        let argv = strip_compiler_wrappers(argv);
        let (compiler, args) = argv.split_first()?;
        let is_c = if super::is_clang_cl_driver(compiler) {
            args.iter().any(|a| matches!(a.as_str(), "/c" | "-c" | "/clang:-c" | "-clang:-c"))
        } else {
            args.iter().any(|a| a == "-c")
        };
        if !is_supported_cc_binary(compiler) || !is_c {
            return None;
        }
        Some(if missing_out {
            MissingOutput
        } else {
            Compile { dir: dir.clone(), out: entry.output.clone(), argv: argv.to_vec() }
        })
    };
    if let Some(args) = &entry.arguments
        && !args.is_empty()
    {
        return compile_item(args);
    }
    let cmd = entry.command.as_deref()?.trim();
    if cmd.is_empty() || (!cmd.contains("-c") && !cmd.contains("/c")) || !fast_starts_with_cc(cmd) {
        return None;
    }
    // Skip full shell-word splitting for unbuilt Ninja edges whose `.o` is absent on disk.
    if missing_out && !cmd.starts_with(['"', '\'']) && cmd.split_ascii_whitespace().any(|t| matches!(t, "-c" | "/c")) {
        return Some(MissingOutput);
    }
    compile_item(&split_shell_command(cmd)?)
}

/// Seed `layr-cc` action cache (`cc:` + `dm:`) from compilation database entries without recompiling.
pub fn seed_compdb(pool: &ObjectPool, db: &ProjectDb, entries: &[CompDbEntry], opts: &SeedOptions) -> Result<SeedReport> {
    let started = Instant::now();
    let mut canon_dirs = HashMap::new();
    for entry in entries {
        canon_dirs.entry(entry.directory.as_str()).or_insert_with(|| {
            let raw = PathBuf::from(&entry.directory);
            canonicalize(&raw).unwrap_or(raw)
        });
    }

    let run_pipeline = || -> Vec<EntryOutcome> {
        let mut work: Vec<_> = entries.par_iter().filter_map(|e| classify_entry(e, &canon_dirs)).collect();
        if let Some(lim) = opts.limit {
            let mut n = 0;
            if let Some(p) = work.iter().position(|x| {
                n += usize::from(matches!(x, Compile { .. }));
                n >= lim
            }) {
                work.truncate(p + 1);
            }
        }
        let mut ninja_deps = HashMap::new();
        for item in &work {
            if let Compile { dir, .. } = item {
                ninja_deps.entry(dir.clone()).or_insert_with(|| NinjaDepsMap::load(dir));
            }
        }
        let version_memo = Mutex::new(HashMap::new());
        work.par_iter().map(|item| seed_one(pool, db, item, &opts.env, &ninja_deps, &version_memo)).collect()
    };
    let outcomes = if let Some(jobs) = opts.jobs.filter(|&j| j > 0) {
        rayon::ThreadPoolBuilder::new().num_threads(jobs).build()?.install(run_pipeline)
    } else {
        run_pipeline()
    };

    let mut report = SeedReport { total: outcomes.len(), ..SeedReport::default() };
    for outcome in outcomes {
        match outcome {
            Seeded => report.seeded += 1,
            AlreadyCached => report.already_cached += 1,
            SkippedStale => report.skipped_stale += 1,
            SkippedPassthrough(reason) => {
                report.skipped_passthrough += 1;
                *report.passthrough_reasons.entry(reason).or_default() += 1;
            }
        }
    }
    report.elapsed_ms = started.elapsed().as_millis() as u64;
    Ok(report)
}

fn file_mtime(cwd: &Path, p: &Path) -> Option<SystemTime> {
    metadata(resolve_under(cwd, p)).ok().filter(|m| m.is_file())?.modified().ok()
}

fn all_deps_not_newer(cwd: &Path, deps: &[String], obj_mtime: SystemTime) -> bool {
    deps.iter().all(|dep| file_mtime(cwd, Path::new(dep)).is_some_and(|t| t <= obj_mtime))
}

fn check_object_fresh(cwd: &Path, parsed: &ParsedCompile, ninja_deps: &HashMap<PathBuf, NinjaDepsMap>) -> Option<SystemTime> {
    let obj_meta = metadata(resolve_under(cwd, &parsed.output_file)).ok().filter(|m| m.is_file())?;
    let obj_mtime = obj_meta.modified().ok()?;
    if file_mtime(cwd, &parsed.input_file)? > obj_mtime {
        return None;
    }
    let obj_stat = FileStatKey::of(&obj_meta);
    let obj_m = (obj_stat.mtime_secs, obj_stat.mtime_nanos as i64);
    let obj_c = (obj_stat.ctime_secs, obj_stat.ctime_nanos);
    let stat_newer = |s: &FileStatKey| {
        let mt = (s.mtime_secs, s.mtime_nanos as i64);
        let ct = (s.ctime_secs, s.ctime_nanos);
        mt > obj_m || (s.ctime_secs > 0 && (ct > obj_m || ct > obj_c))
    };
    for (prof_path, _) in &parsed.profile_inputs {
        let pm = metadata(prof_path).ok().filter(|m| m.is_file())?;
        if stat_newer(&FileStatKey::of(&pm)) || profile_symlink_stats(prof_path)?.iter().any(stat_newer) {
            return None;
        }
    }
    if let Some(dep_rel) = &parsed.dep_file {
        let abs_dep = resolve_under(cwd, dep_rel);
        let ok = if abs_dep.is_file() {
            let deps = parse_makefile_deps(&read_to_string(&abs_dep).ok()?);
            !deps.is_empty() && all_deps_not_newer(cwd, &deps, obj_mtime)
        } else {
            ninja_deps
                .get(cwd)
                .and_then(|m| m.get(&parsed.output_file))
                .is_some_and(|e| e.matches_mtime(obj_mtime) && all_deps_not_newer(cwd, &e.deps, obj_mtime))
        };
        if !ok {
            return None;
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
    if let Some(cached) = memo.lock().ok().and_then(|g| g.get(&key).cloned()) {
        return cached;
    }
    let probed = compiler_version_fingerprint(db, compiler, cwd, env);
    if let Ok(mut guard) = memo.lock() {
        guard.insert(key, probed.clone());
    }
    probed
}

fn extract_output_arg(compiler: &str, args: &[String]) -> Option<PathBuf> {
    if super::is_clang_cl_driver(compiler) {
        return super::clang_cl::extract_fo_arg(args);
    }
    let i = args.iter().position(|a| a.starts_with("-o"))?;
    match &args[i][2..] {
        "" => args.get(i + 1).map(PathBuf::from),
        joined => Some(PathBuf::from(joined)),
    }
}

fn seed_one(
    pool: &ObjectPool,
    db: &ProjectDb,
    item: &WorkItem,
    env: &BTreeMap<String, String>,
    ninja_deps: &HashMap<PathBuf, NinjaDepsMap>,
    version_memo: &Mutex<HashMap<(String, PathBuf), Option<String>>>,
) -> EntryOutcome {
    use PrepOutcome as PO;
    let Compile { dir: cwd, out, argv } = item else { return SkippedStale };
    let pass = |s: &str| SkippedPassthrough(s.into());
    let (compiler, compiler_args) = (&argv[0], &argv[1..]);
    if let Some(out) = out.as_deref().map(PathBuf::from).or_else(|| extract_output_arg(compiler, compiler_args))
        && !resolve_under(cwd, &out).is_file()
    {
        return SkippedStale;
    }
    let parsed = match parse_cacheable_compile(db, compiler, compiler_args, cwd) {
        Ok(p) => p,
        Err(reasons) => return SkippedPassthrough(reasons.join("; ")),
    };
    if parsed.thinlto_index.is_some() {
        return pass("ThinLTO backend command");
    }
    let Some(obj_mtime) = check_object_fresh(cwd, &parsed, ninja_deps) else { return SkippedStale };
    let ctx = ActionExecCtx {
        cwd: cwd.to_path_buf(),
        env: env.clone(),
        disable_direct: false,
        action_cache_max_bytes: env_action_cache_max_bytes(),
    };
    let prep = match CompilePrep::init(compiler, &parsed, &ctx, false, || {
        memoized_compiler_version(db, compiler, cwd, env, version_memo)
    }) {
        Ok(Ok(p)) => p,
        Ok(Err(r)) => return pass(r),
        Err(_) => return SkippedStale,
    };
    if prep.direct && direct_manifest_valid_and_cached(pool, db, &prep.direct_key) {
        return AlreadyCached;
    }

    let clang_pp = prep.clang_pp;
    let prepared =
        match PreparedCompileMiss::prepare(compiler, &parsed, &ctx, prep, |deps| all_deps_not_newer(cwd, deps, obj_mtime)) {
            PO::Ready(p) => p,
            PO::Stale => return SkippedStale,
            PO::Passthrough(r) => return pass(r),
        };
    if matches!(prepared.direct_prep, Retryable) {
        return SkippedStale;
    }
    let cc_already = artifact_cached(pool, db, &prepared.action_key);
    let dm_needed = matches!(prepared.direct_prep, Ready(_) | Uncacheable(_))
        && !is_direct_uncacheable(&prepared.direct_key, &prepared.action_key)
        && !direct_manifest_valid_and_cached(pool, db, &prepared.direct_key);
    if cc_already && !dm_needed {
        return AlreadyCached;
    }
    if !inputs_unchanged(&prepared) || !profile_inputs_unchanged(db, &prepared) {
        return SkippedStale;
    }
    let owned_dep = if dm_needed && prepared.dep_file.is_some() && prepared.depfile.is_none() {
        let Some(txt) = resolve_mmd_dep(compiler, &parsed, &ctx, &prepared.headers, clang_pp) else {
            return SkippedStale;
        };
        Some(txt)
    } else {
        None
    };

    let cap = effective_action_cache_budget(db, cwd, ctx.action_cache_max_bytes);
    let obj_len = if !cc_already {
        let Ok(obj_bytes) = read(resolve_under(cwd, &prepared.output_file)) else { return SkippedStale };
        if file_mtime(cwd, &prepared.output_file) != Some(obj_mtime) {
            return SkippedStale;
        }
        let Ok((local, _, payload)) = store_cc_object(pool, db, &prepared.action_key, &obj_bytes, cap) else {
            return pass("failed to store object blob");
        };
        if !local {
            return pass("artifact exceeds action cache budget");
        }
        payload.len() as u64
    } else {
        action_row_bytes(db, &prepared.action_key)
    };
    let manifest_dep = prepared.depfile.as_deref().or(owned_dep.as_deref());
    let dm_stored = if dm_needed { store_direct_bytes(pool, db, &prepared, manifest_dep, cap, true) } else { 0 };
    if cc_already && dm_stored == 0 {
        return AlreadyCached;
    }
    prune_action_budget(db, cap, &[(&prepared.action_key, obj_len), (&prepared.direct_key, dm_stored)]);
    Seeded
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::ActionCache;
    use layr_core::Repo;
    use std::fs;
    use std::process::Command;

    fn has_clang() -> bool {
        Command::new("clang++").arg("--version").output().is_ok_and(|o| o.status.success())
    }

    fn build_ninja_deps_v4(paths: &[&str], out_id: u32, mtime_ns: u64, dep_ids: &[u32]) -> Vec<u8> {
        let mut buf = vec![];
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
        let layr_cc: Vec<_> =
            ["/usr/local/bin/layr-cc", "clang++", "-c", "a.cc", "-o", "a.o"].into_iter().map(String::from).collect();
        assert_eq!(strip_compiler_wrappers(&layr_cc)[0], "clang++");
        let layr_sub: Vec<_> =
            ["layr", "cache", "cc", "--", "clang++", "-c", "a.cc", "-o", "a.o"].into_iter().map(String::from).collect();
        assert_eq!(strip_compiler_wrappers(&layr_sub)[0], "clang++");
        assert!(split_shell_command(r#"clang++ "unterminated"#).is_none());
        let win =
            split_shell_command(r#""C:\Program Files\LLVM\bin\clang-cl.exe" /nologo /c /Foout\a.obj src\a.cc -DFOO=\"bar\""#)
                .unwrap();
        assert_eq!(
            win,
            vec![r"C:\Program Files\LLVM\bin\clang-cl.exe", "/nologo", "/c", r"/Foout\a.obj", r"src\a.cc", r#"-DFOO="bar""#,]
        );
        // P2-R2-2: on Unix, plain clang-cl and POSIX paths keep POSIX shell splitting; drive/UNC paths use Windows splitting.
        assert_eq!(
            split_shell_command("clang-cl /c /DA='1' /Foa.obj a.cc").unwrap(),
            vec!["clang-cl", "/c", "/DA=1", "/Foa.obj", "a.cc"]
        );
        assert_eq!(
            split_shell_command("/opt/llvm/bin/clang-cl /c /DA='1' /Foa.obj a.cc").unwrap(),
            vec!["/opt/llvm/bin/clang-cl", "/c", "/DA=1", "/Foa.obj", "a.cc"]
        );
        assert_eq!(
            split_shell_command(r"C:/LLVM/bin/clang-cl.exe /c /Foout\a.obj a.cc").unwrap(),
            vec!["C:/LLVM/bin/clang-cl.exe", "/c", r"/Foout\a.obj", "a.cc"]
        );
        assert_eq!(
            split_shell_command(r"\\srv\share\clang-cl.exe /c /Foout\a.obj a.cc").unwrap(),
            vec![r"\\srv\share\clang-cl.exe", "/c", r"/Foout\a.obj", "a.cc"]
        );
        assert!(split_shell_command(r#"C:\LLVM\bin\clang-cl.exe "unterminated"#).is_none());
        let cl_args: Vec<String> = ["/c", "/Fob", "a.cc"].into_iter().map(String::from).collect();
        assert_eq!(extract_output_arg("clang-cl.exe", &cl_args), Some(PathBuf::from("b.obj")));
        let bare_fo: Vec<String> = ["/c", "/Fo", "b.obj", "a.cc"].into_iter().map(String::from).collect();
        assert_eq!(extract_output_arg("clang-cl.exe", &bare_fo), None);
        let posix_fo: Vec<String> = ["-c", "/Foo/x.c", "-o", "x.o"].into_iter().map(String::from).collect();
        assert_eq!(extract_output_arg("clang", &posix_fo), Some(PathBuf::from("x.o")));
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
        let b_ns = metadata(build.join("b.o")).unwrap().modified().unwrap().duration_since(UNIX_EPOCH).unwrap().as_nanos() as u64;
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
        let orig_obj = read(build.join("a.o")).unwrap();
        fs::remove_file(build.join("a.o")).unwrap();
        let mut ctx = ActionExecCtx { cwd: fs::canonicalize(&build).unwrap(), ..ActionExecCtx::from_current_process() };
        let orig_path = ctx.env.get("PATH").cloned().unwrap_or_else(|| "/usr/bin:/bin".into());
        ctx.env.insert("PATH".into(), format!("/mutated/path/dir:{orig_path}"));
        let argv: Vec<_> =
            ["clang++", "-MMD", "-MF", "a.o.d", "-O2", "-c", "a.cc", "-o", "a.o"].into_iter().map(String::from).collect();
        ActionCache::zero_stats(&repo.db).unwrap();
        match ActionCache::lookup_in_ctx(&repo.pool, &repo.db, &argv, &ctx, None).unwrap() {
            crate::ActionLookupOutcome::Hit { .. } => {}
            other => panic!("expected Direct Mode hit from seeded cache, got {other:?}"),
        }
        assert_eq!(read(build.join("a.o")).unwrap(), orig_obj);
        assert_eq!(ActionCache::stats(&repo.db).unwrap().direct_hits, 1);

        // Seeding a TU with `__DATE__` in a header skips caching via `-Wdate-time`.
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
        let rep_dt = seed_compdb(&repo.pool, &repo.db, &date_entry, &opts).unwrap();
        assert_eq!((rep_dt.seeded, rep_dt.skipped_passthrough), (0, 1));

        // P3-16: seeding a TU with an uncacheable Direct Mode header reports Seeded once, then AlreadyCached.
        fs::write(
            build.join("unc.h"),
            "#define OPT_HDR \"opt.h\"\n#if __has_include(OPT_HDR)\nstatic const int kUnc = 1;\n#else\nstatic const int kUnc = 2;\n#endif\n",
        )
        .unwrap();
        fs::write(build.join("unc.cc"), "#include \"unc.h\"\nint d() { return kUnc; }\n").unwrap();
        assert!(
            Command::new("clang++")
                .current_dir(&build)
                .args(["-MMD", "-MF", "unc.o.d", "-O2", "-c", "unc.cc", "-o", "unc.o"])
                .status()
                .unwrap()
                .success()
        );
        let unc_entry = [mk("clang++ -MMD -MF unc.o.d -O2 -c unc.cc -o unc.o", "unc.cc", "unc.o")];
        let rep_d1 = seed_compdb(&repo.pool, &repo.db, &unc_entry, &opts).unwrap();
        assert_eq!((rep_d1.seeded, rep_d1.already_cached), (1, 0));
        let rep_d2 = seed_compdb(&repo.pool, &repo.db, &unc_entry, &opts).unwrap();
        assert_eq!((rep_d2.seeded, rep_d2.already_cached), (0, 1));

        let _ = fs::remove_dir_all(&root);
    }
    #[test]
    fn seed_cc_unix_clang_cl_uses_posix_shell_splitting() {
        let Some(cc) = [
            "/opt/homebrew/opt/llvm@22/bin/clang-cl",
            "/opt/homebrew/opt/llvm/bin/clang-cl",
            "/usr/local/opt/llvm/bin/clang-cl",
            "clang-cl",
        ]
        .into_iter()
        .find(|c| Command::new(c).arg("--version").output().is_ok_and(|o| o.status.success())) else {
            eprintln!("skipping seed_cc_unix_clang_cl_uses_posix_shell_splitting: clang-cl not found");
            return;
        };
        let root = std::env::temp_dir().join(format!("layr-seed-cl-posix-{}", rand::random::<u64>()));
        let repo = Repo::init(root.join("home"), "seedcl").unwrap();
        let build = root.join("out");
        fs::create_dir_all(&build).unwrap();
        fs::write(build.join("a.cc"), "int v() { return A; }\n").unwrap();
        let cmd_str = format!("{cc} /nologo /c /Brepro /DA='1' /Foa.obj a.cc");
        let st = Command::new("sh").current_dir(&build).args(["-c", &cmd_str]).status().unwrap();
        assert!(st.success(), "sh -c failed for {cmd_str}");
        let orig_obj = fs::read(build.join("a.obj")).unwrap();
        let entry = CompDbEntry {
            directory: build.to_string_lossy().into_owned(),
            command: Some(cmd_str),
            arguments: None,
            file: Some("a.cc".into()),
            output: Some("a.obj".into()),
        };
        let rep = seed_compdb(&repo.pool, &repo.db, &[entry], &SeedOptions::default()).unwrap();
        assert_eq!((rep.seeded, rep.skipped_passthrough, rep.skipped_stale), (1, 0, 0), "{rep:?}");
        fs::remove_file(build.join("a.obj")).unwrap();
        let ctx = ActionExecCtx { cwd: fs::canonicalize(&build).unwrap(), ..ActionExecCtx::from_current_process() };
        let argv: Vec<String> =
            [cc, "/nologo", "/c", "/Brepro", "/DA=1", "/Foa.obj", "a.cc"].into_iter().map(String::from).collect();
        assert!(matches!(
            ActionCache::lookup_in_ctx(&repo.pool, &repo.db, &argv, &ctx, None).unwrap(),
            crate::ActionLookupOutcome::Hit { .. }
        ));
        assert_eq!(fs::read(build.join("a.obj")).unwrap(), orig_obj);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn seed_cc_always_regenerates_mmd_depfile_instead_of_trusting_on_disk_dep() {
        if !has_clang() {
            return;
        }
        let root = std::env::temp_dir().join(format!("layr-seed-mmd-{}", rand::random::<u64>()));
        let repo = Repo::init(root.join("home"), "seedmmd").unwrap();
        let build = root.join("out");
        fs::create_dir_all(build.join("inc")).unwrap();
        fs::create_dir_all(build.join("obj")).unwrap();
        fs::write(build.join("inc/u.h"), "#define U 7\n").unwrap();
        fs::write(build.join("p.c"), "#include \"u.h\"\nint p(void) { return U; }\n").unwrap();
        assert!(
            Command::new("clang")
                .current_dir(&build)
                .args(["-MMD", "-MF", "obj/p.o.d", "-Iinc", "-c", "p.c", "-o", "obj/p.o"])
                .status()
                .unwrap()
                .success()
        );
        let expected_dep = fs::read_to_string(build.join("obj/p.o.d")).unwrap();
        assert!(expected_dep.contains("obj/p.o:") && expected_dep.contains("inc/u.h"), "{expected_dep:?}");

        // Overwrite on-disk .d with a valid subset that has the wrong target and omits inc/u.h.
        fs::write(build.join("obj/p.o.d"), "WRONG.o: p.c\n").unwrap();
        let past = SystemTime::now() - Duration::from_secs(60);
        for rel in ["p.c", "inc/u.h"] {
            let f = fs::File::open(build.join(rel)).unwrap();
            layr_objects::fsutil::set_mtime(&f, past).unwrap();
        }
        let entry = CompDbEntry {
            directory: build.to_string_lossy().to_string(),
            command: Some("clang -MMD -MF obj/p.o.d -Iinc -c p.c -o obj/p.o".into()),
            arguments: None,
            file: Some("p.c".into()),
            output: Some("obj/p.o".into()),
        };
        let opts = SeedOptions { jobs: Some(1), ..SeedOptions::default() };
        let rep = seed_compdb(&repo.pool, &repo.db, &[entry], &opts).unwrap();
        assert_eq!((rep.seeded, rep.skipped_stale, rep.skipped_passthrough), (1, 0, 0));

        fs::remove_file(build.join("obj/p.o")).unwrap();
        fs::remove_file(build.join("obj/p.o.d")).unwrap();
        let ctx = ActionExecCtx { cwd: fs::canonicalize(&build).unwrap(), ..ActionExecCtx::from_current_process() };
        let argv: Vec<String> =
            ["clang", "-MMD", "-MF", "obj/p.o.d", "-Iinc", "-c", "p.c", "-o", "obj/p.o"].into_iter().map(String::from).collect();
        ActionCache::zero_stats(&repo.db).unwrap();
        match ActionCache::lookup_in_ctx(&repo.pool, &repo.db, &argv, &ctx, None).unwrap() {
            crate::ActionLookupOutcome::Hit { .. } => {}
            other => panic!("expected Direct Mode hit, got {other:?}"),
        }
        assert_eq!(ActionCache::stats(&repo.db).unwrap().direct_hits, 1);
        let restored_dep = fs::read_to_string(build.join("obj/p.o.d")).unwrap();
        assert_eq!(restored_dep, expected_dep);
        assert!(!restored_dep.contains("WRONG.o"));

        let _ = fs::remove_dir_all(&root);
    }

    fn find_llvm_profdata() -> Option<PathBuf> {
        if Command::new("llvm-profdata").arg("--help").output().is_ok_and(|o| o.status.success()) {
            return Some(PathBuf::from("llvm-profdata"));
        }
        let out = Command::new("xcrun").args(["--find", "llvm-profdata"]).output().ok().filter(|o| o.status.success())?;
        let p = PathBuf::from(String::from_utf8_lossy(&out.stdout).trim());
        p.is_file().then_some(p)
    }

    #[test]
    fn seed_cc_skips_stale_object_when_profile_is_newer() {
        if !has_clang() {
            return;
        }
        let Some(profdata) = find_llvm_profdata() else {
            eprintln!("skipping seed_cc_skips_stale_object_when_profile_is_newer: missing llvm-profdata");
            return;
        };
        let root = std::env::temp_dir().join(format!("layr-seed-prof-{}", rand::random::<u64>()));
        let repo = Repo::init(root.join("home"), "seedprof").unwrap();
        let build = root.join("out");
        fs::create_dir_all(&build).unwrap();
        fs::write(build.join("a.cc"), "int a(int x) { return x + 1; }\n").unwrap();
        let make_prof = |name: &str, count: u64| {
            let txt = build.join(format!("{name}.proftext"));
            let out = build.join(format!("{name}.profdata"));
            fs::write(&txt, format!("a\n# Func Hash:\n0\n# Num Counters:\n1\n# Counter Values:\n{count}\n")).unwrap();
            assert!(
                Command::new(&profdata)
                    .current_dir(&build)
                    .args(["merge", "-output", out.to_str().unwrap(), txt.to_str().unwrap()])
                    .status()
                    .unwrap()
                    .success()
            );
            out
        };
        let p1 = make_prof("p1", 10);
        let p2 = make_prof("p2", 9999);
        let cur = build.join("cur");
        fs::copy(&p1, &cur).unwrap();

        let compile = || {
            assert!(
                Command::new("clang++")
                    .current_dir(&build)
                    .args(["-MMD", "-MF", "a.o.d", "-O2", "-fprofile-use=cur", "-c", "a.cc", "-o", "a.o"])
                    .status()
                    .unwrap()
                    .success()
            );
        };
        compile();
        let entry = CompDbEntry {
            directory: build.to_string_lossy().to_string(),
            command: Some("clang++ -MMD -MF a.o.d -O2 -fprofile-use=cur -c a.cc -o a.o".into()),
            arguments: None,
            file: Some("a.cc".into()),
            output: Some("a.o".into()),
        };
        let opts = SeedOptions { jobs: Some(1), ..SeedOptions::default() };

        // Replace cur with newer profile (newer mtime and ctime) -> must skip seeding.
        let _ = layr_objects::fsutil::advance_clock_marker(&build.join("a.o"));
        fs::copy(&p2, &cur).unwrap();
        let rep1 = seed_compdb(&repo.pool, &repo.db, std::slice::from_ref(&entry), &opts).unwrap();
        assert_eq!((rep1.seeded, rep1.skipped_stale), (0, 1));

        // Backdate cur mtime while ctime remains newer than a.o -> must still skip seeding.
        let f = fs::File::open(&cur).unwrap();
        layr_objects::fsutil::set_mtime(&f, SystemTime::now() - Duration::from_secs(60)).unwrap();
        drop(f);
        let rep2 = seed_compdb(&repo.pool, &repo.db, std::slice::from_ref(&entry), &opts).unwrap();
        assert_eq!((rep2.seeded, rep2.skipped_stale), (0, 1));

        // Recompile against current profile -> seeds cleanly.
        compile();
        let rep3 = seed_compdb(&repo.pool, &repo.db, std::slice::from_ref(&entry), &opts).unwrap();
        assert_eq!((rep3.seeded, rep3.skipped_stale), (1, 0));

        let _ = fs::remove_dir_all(&root);
    }
}
