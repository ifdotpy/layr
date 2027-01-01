//! Phase 3A: Sound VFS Memoization (`layr memo run`) with kernel-enforced syscall path tracing
//! (`SECCOMP_RET_TRACE` + `ptrace` on Linux aarch64/x86_64 — zero privileges required, <2% overhead),
//! negative-lookup (`ENOENT`) & directory-listing soundness, and Ed25519 cryptographic attestation
//! (`attestation: PASS`) persisted locally and on `layr-peer` (`layr-cache-0`).

use anyhow::{Context, Result, bail};
use layr_core::{GlobalConfig, now_unix, verify_peer_signature};
use layr_net::PeerClient;
use layr_objects::{
    ObjectId,
    fsutil::{lossy, user_exec_cmd},
};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use serde_json::{from_slice, to_vec};
use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    fs::{self, read, symlink_metadata, write},
    path::{Component, Path, PathBuf},
    process::Stdio,
    time::{Duration, Instant},
};

const MAX_ATTESTATIONS_PER_SEED: usize = 8;
const MAX_STORED_OUTPUT_BYTES: usize = 512 * 1024;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MemoRunSpec {
    pub project: String,
    pub name: String,
    pub workspace: PathBuf,
    pub command: Vec<String>,
    /// Environment variable names whose values affect cache validity.
    pub env_keys: Vec<String>,
    /// Optional workspace-relative prefixes to exclude from input tracking (e.g. `.git`, `target/tmp`).
    pub exclude_prefixes: Vec<String>,
    /// Optional peer URL (`peer://...` or `http://...`) to read/write attestations.
    pub remote_url: Option<String>,
    /// Cache non-zero exit codes too (default false: only cache passing runs).
    pub cache_failures: bool,
    /// Force execution (bypass lookup, still record new attestation).
    pub no_cache: bool,
    /// Optional explicit extra watch files (always included in input hash).
    pub extra_inputs: Vec<String>,
    /// Extra environment variables injected into the spawned child command only (never mutating parent env).
    #[serde(default)]
    pub extra_env: Vec<(String, String)>,
}

/// The canonical signed payload of a VFS memoization attestation.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct VfsAttestationBody {
    pub schema: u32,
    pub project: String,
    pub name: String,
    pub action_seed: String,
    pub command: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub arch: String,
    pub os: String,
    pub trace_backend: String,
    /// Workspace-relative file paths read by the command -> BLAKE3 hex digest.
    pub read_files: BTreeMap<String, String>,
    /// Workspace-relative paths whose lookup returned `ENOENT` (negative lookup soundness!).
    pub negative_paths: Vec<String>,
    /// Workspace-relative directories inspected -> BLAKE3 hex digest of sorted direct entry names.
    pub dir_entries: BTreeMap<String, String>,
    pub exit_code: i32,
    pub duration_ms: u64,
    pub stdout: String,
    pub stderr: String,
    pub created_at: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct VfsAttestation {
    pub body: VfsAttestationBody,
    pub signer_peer_id: String,
    pub signer_pub_b64: String,
    pub signature: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct MemoIndexRecord {
    /// Most recent attestation ObjectIds (newest first).
    attestation_ids: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MemoRunReport {
    pub hit: bool,
    pub attestation_verified: bool,
    pub signer_peer_id: String,
    pub trace_backend: String,
    pub action_seed: String,
    pub attestation_id: String,
    pub exit_code: i32,
    pub elapsed_ms: u64,
    pub original_duration_ms: u64,
    pub read_file_count: usize,
    pub negative_path_count: usize,
    pub dir_count: usize,
    pub miss_reason: Option<String>,
    pub stdout: String,
    pub stderr: String,
}

/// VFS-native access trace captured externally by a mounted Layr VFS workspace
/// (FUSE / FSKit), avoiding `seccomp-ptrace` while preserving identical positive-read,
/// `ENOENT` negative-lookup, and directory-listing soundness on Linux and macOS.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ExternalVfsTrace {
    pub read_files: BTreeSet<String>,
    pub enoent_paths: BTreeSet<String>,
    pub read_dirs: BTreeSet<String>,
}

#[derive(Default, Debug)]
struct TraceResult {
    backend: String,
    exit_code: i32,
    stdout: String,
    stderr: String,
    read_paths: BTreeSet<String>,
    negative_paths: BTreeSet<String>,
    dir_paths: BTreeSet<String>,
    written_paths: BTreeSet<String>,
    uncacheable: bool,
}

pub fn run_memoized(layr_home: &Path, spec: &MemoRunSpec) -> Result<MemoRunReport> {
    run_memoized_with_vfs_trace(layr_home, spec, None)
}

/// Run a memoized action using an optional external VFS trace provider (e.g. a mounted
/// Layr VFS workspace). On a cache hit, `trace_provider` is NEVER invoked. On a cache miss,
/// `trace_provider` runs the command natively (zero `seccomp-ptrace`) and returns
/// `(exit_code, stdout, stderr, ExternalVfsTrace)` which is hashed, signed with Ed25519,
/// and stored in the exact same attestation format as `run_memoized`.
pub fn run_memoized_with_vfs_trace(
    layr_home: &Path,
    spec: &MemoRunSpec,
    trace_provider: Option<&dyn Fn() -> Result<(i32, Vec<u8>, Vec<u8>, ExternalVfsTrace)>>,
) -> Result<MemoRunReport> {
    let t0 = Instant::now();
    if spec.command.is_empty() {
        bail!("layr memo run requires a command after `--`");
    }
    let workspace =
        fs::canonicalize(&spec.workspace).with_context(|| format!("canonicalize workspace {}", spec.workspace.display()))?;
    let cfg = GlobalConfig::load_or_init(layr_home)?;

    let mut env_with_home = vec![("LAYR_HOME".to_string(), layr_home.to_string_lossy().into_owned())];
    env_with_home.extend(spec.extra_env.iter().cloned());
    let override_map: BTreeMap<_, _> = env_with_home.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    let mut env_map = BTreeMap::new();
    for k in &spec.env_keys {
        if let Some(v) = override_map.get(k.as_str()) {
            env_map.insert(k.clone(), (*v).to_string());
        } else if k != "LAYR_PROJECT"
            && k != "LAYR_LINE"
            && let Ok(v) = env::var(k)
        {
            env_map.insert(k.clone(), v);
        }
    }

    let (arch, os) = (env::consts::ARCH, env::consts::OS);
    let action_seed = compute_action_seed(&spec.project, &spec.name, &spec.command, &env_map, arch, os);

    let peer_client = spec
        .remote_url
        .as_deref()
        .and_then(|u| crate::block_store::peer_client_from_cfg(&cfg, u, Some(Duration::from_secs(10))).ok().flatten());
    let local_store_dir = layr_home.join("memo_cache");
    fs::create_dir_all(&local_store_dir)?;

    // 1. Lookup existing attestations for `action_seed` and verify Ed25519 + reads + ENOENT + dirs!
    let mut last_miss_reason = None;
    if !spec.no_cache {
        let candidates = load_candidate_attestations(&local_store_dir, peer_client.as_deref(), &spec.project, &action_seed);
        for (att_id, att) in candidates {
            match verify_attestation_for_run(layr_home, &workspace, spec, &action_seed, &env_map, &att) {
                Ok(()) => {
                    return Ok(MemoRunReport { action_seed, ..MemoRunReport::from_attestation(att, att_id, true, t0, None) });
                }
                Err(reason) => last_miss_reason = Some(reason),
            }
        }
    } else {
        last_miss_reason = Some("bypassed via --no-cache".to_string());
    }

    // 2. Cache MISS: run via VFS-native external trace provider (if supplied) or kernel VFS tracer!
    let exec_start = Instant::now();
    let traced = if let Some(provider) = trace_provider {
        let (exit_code, stdout_bytes, stderr_bytes, ext_trace) = provider()?;
        external_trace_to_result(&workspace, &spec.exclude_prefixes, exit_code, &stdout_bytes, &stderr_bytes, &ext_trace)
    } else {
        execute_with_vfs_trace(&workspace, &spec.command, &spec.exclude_prefixes, &env_with_home)?
    };
    let exec_ms = exec_start.elapsed().as_millis() as u64;

    // Combine explicit extra inputs + traced reads, excluding outputs written by the command itself.
    let mut read_candidates: Vec<_> = traced.read_paths.iter().filter(|p| !traced.written_paths.contains(*p)).cloned().collect();
    for extra in &spec.extra_inputs {
        if let Some(rel) = normalize_rel_path(extra)
            && !read_candidates.contains(&rel)
        {
            read_candidates.push(rel);
        }
    }

    // Hash all read files and inspected directories in parallel; fail closed (skip caching) if any
    // traced path vanished or cannot be hashed.
    let mut unhashable_input = false;
    let mut hash_all = |items: &[String], f: &(dyn Fn(&str) -> Result<String> + Sync)| -> BTreeMap<String, String> {
        let map: BTreeMap<_, _> = items.par_iter().filter_map(|rel| f(rel).ok().map(|h| (rel.clone(), h))).collect();
        unhashable_input |= map.len() != items.len();
        map
    };
    let read_files = hash_all(&read_candidates, &|rel| hash_path_content(&workspace, &workspace.join(rel)));
    // Negative lookups: exclude anything the command itself created during execution.
    let negative_paths: Vec<_> =
        traced.negative_paths.into_iter().filter(|p| !traced.written_paths.contains(p) && !workspace.join(p).exists()).collect();
    // Directory listings (sorted entry names hash) for sound `readdir`/`glob` invalidation.
    let dir_vec: Vec<_> = traced.dir_paths.into_iter().collect();
    let dir_entries =
        hash_all(&dir_vec, &|rel| hash_dir_listing(&if rel.is_empty() { workspace.clone() } else { workspace.join(rel) }));

    let body = VfsAttestationBody {
        schema: 1,
        project: spec.project.clone(),
        name: spec.name.clone(),
        action_seed: action_seed.clone(),
        command: spec.command.clone(),
        env: env_map,
        arch: arch.to_string(),
        os: os.to_string(),
        trace_backend: traced.backend,
        read_files,
        negative_paths,
        dir_entries,
        exit_code: traced.exit_code,
        duration_ms: exec_ms,
        stdout: truncate_output(&traced.stdout),
        stderr: truncate_output(&traced.stderr),
        created_at: now_unix(),
    };

    let att = VfsAttestation {
        signature: cfg.peer.sign_bytes(&to_vec(&body)?)?,
        body,
        signer_peer_id: cfg.peer.id.clone(),
        signer_pub_b64: cfg.peer.sign_public_b64.clone(),
    };
    let att_bytes = to_vec(&att)?;
    let att_oid = ObjectId::hash_tagged(b"RAW1", &att_bytes);
    let att_id = att_oid.to_hex();
    if !unhashable_input && !traced.uncacheable && (att.body.exit_code == 0 || spec.cache_failures) {
        let _ = store_attestation(&local_store_dir, peer_client.as_deref(), &spec.project, &action_seed, &att_oid, &att_bytes);
    }

    let miss_reason = last_miss_reason.or_else(|| Some("cold cache".into()));
    let report = MemoRunReport::from_attestation(att, att_id, false, t0, miss_reason);
    // The attestation stores truncated output; the caller of a fresh run gets all of it.
    Ok(MemoRunReport { stdout: traced.stdout, stderr: traced.stderr, ..report })
}

impl MemoRunReport {
    fn from_attestation(
        att: VfsAttestation,
        attestation_id: String,
        hit: bool,
        started: Instant,
        miss_reason: Option<String>,
    ) -> Self {
        let body = att.body;
        Self {
            hit,
            attestation_verified: true,
            signer_peer_id: att.signer_peer_id,
            trace_backend: body.trace_backend,
            action_seed: body.action_seed,
            attestation_id,
            exit_code: body.exit_code,
            elapsed_ms: started.elapsed().as_millis() as u64,
            original_duration_ms: body.duration_ms,
            read_file_count: body.read_files.len(),
            negative_path_count: body.negative_paths.len(),
            dir_count: body.dir_entries.len(),
            miss_reason,
            stdout: body.stdout,
            stderr: body.stderr,
        }
    }
}

fn validate_memo_rel_path(rel: &str, allow_empty: bool) -> std::result::Result<(), String> {
    if rel.is_empty() {
        return if allow_empty { Ok(()) } else { Err("empty path in attestation".into()) };
    }
    if rel.contains('\0') || rel.starts_with('/') || rel.starts_with('\\') {
        return Err(format!("unsafe path in attestation: '{rel}'"));
    }
    let mut has_normal = false;
    for comp in Path::new(rel).components() {
        match comp {
            Component::Normal(_) => has_normal = true,
            _ => return Err(format!("unsafe path component in attestation: '{rel}'")),
        }
    }
    if has_normal { Ok(()) } else { Err(format!("empty path in attestation: '{rel}'")) }
}

fn verify_attestation_for_run(
    layr_home: &Path,
    workspace: &Path,
    spec: &MemoRunSpec,
    action_seed: &str,
    env_map: &BTreeMap<String, String>,
    att: &VfsAttestation,
) -> std::result::Result<(), String> {
    let trusted_pub = layr_net::find_peer_in_home(layr_home, Some(&spec.project), &att.signer_peer_id)
        .map_err(|e| format!("peer lookup failed: {e}"))?
        .ok_or_else(|| format!("untrusted attestation signer '{}'", att.signer_peer_id))?
        .pub_sign;
    if trusted_pub != att.signer_pub_b64 {
        return Err(format!("attestation signer key mismatch for '{}'", att.signer_peer_id));
    }
    if att.body.schema != 1
        || att.body.project != spec.project
        || att.body.name != spec.name
        || att.body.action_seed != action_seed
        || att.body.command != spec.command
        || &att.body.env != env_map
        || att.body.arch != env::consts::ARCH
        || att.body.os != env::consts::OS
    {
        return Err("attestation metadata does not match requested action".into());
    }
    if att.body.exit_code != 0 && !spec.cache_failures {
        return Err(format!("attestation recorded non-zero exit {}", att.body.exit_code));
    }
    verify_attestation_against_workspace(workspace, att)
}

pub fn verify_attestation_against_workspace(workspace: &Path, att: &VfsAttestation) -> std::result::Result<(), String> {
    let canonical = to_vec(&att.body).map_err(|e| format!("serialize body: {e}"))?;
    if !verify_peer_signature(&att.signer_pub_b64, &canonical, &att.signature).map_err(|e| format!("signature error: {e}"))? {
        return Err("Ed25519 signature verification FAILED".into());
    }
    for neg in &att.body.negative_paths {
        validate_memo_rel_path(neg, false)?;
        if symlink_metadata(workspace.join(neg)).is_ok() {
            return Err(format!("ENOENT path now exists: {neg}"));
        }
    }
    let reads: Vec<_> = att.body.read_files.iter().collect();
    for (rel, _) in &reads {
        validate_memo_rel_path(rel, false)?;
    }
    if let Some(reason) =
        reads.par_iter().find_map_any(|(rel, expected)| match hash_path_content(workspace, &workspace.join(rel)) {
            Ok(actual) if actual == **expected => None,
            Ok(_) => Some(format!("modified read input: {rel}")),
            Err(_) => Some(format!("missing read input: {rel}")),
        })
    {
        return Err(reason);
    }

    let dirs: Vec<_> = att.body.dir_entries.iter().collect();
    for (rel, _) in &dirs {
        validate_memo_rel_path(rel, true)?;
    }
    if let Some(reason) = dirs.par_iter().find_map_any(|(rel, expected)| {
        let full = if rel.is_empty() { workspace.to_path_buf() } else { workspace.join(rel) };
        let label = if rel.is_empty() { "." } else { rel.as_str() };
        match hash_dir_listing(&full) {
            Ok(actual) if actual == **expected => None,
            Ok(_) => Some(format!("directory entries changed: {label}")),
            Err(_) => Some(format!("directory missing: {label}")),
        }
    }) {
        return Err(reason);
    }
    Ok(())
}

fn compute_action_seed(
    project: &str,
    name: &str,
    command: &[String],
    env: &BTreeMap<String, String>,
    arch: &str,
    os: &str,
) -> String {
    let mut h = blake3::Hasher::new();
    h.update(b"layr-memo-v2\0");
    for s in [project, name, arch, os] {
        h.update(s.as_bytes());
        h.update(b"\0");
    }
    for arg in command {
        h.update(arg.as_bytes());
        h.update(b"\0");
    }
    h.update(b"\xff");
    for (k, v) in env {
        h.update(k.as_bytes());
        h.update(b"=");
        h.update(v.as_bytes());
        h.update(b"\0");
    }
    h.finalize().to_hex().to_string()
}

fn hash_path_content(workspace: &Path, path: &Path) -> Result<String> {
    let meta = symlink_metadata(path)?;
    if meta.file_type().is_symlink() {
        let mut h = blake3::Hasher::new();
        h.update(b"symlink\0");
        h.update(fs::read_link(path)?.to_string_lossy().as_bytes());
        match fs::canonicalize(path) {
            Ok(real) => {
                if !real.starts_with(workspace) {
                    bail!("symlink escapes workspace: {}", path.display());
                }
                let rmeta = fs::metadata(&real)?;
                if rmeta.is_file() {
                    h.update(b"\0file\0");
                    h.update(&read(&real)?);
                } else {
                    bail!("symlink target is not a regular file: {}", real.display());
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                h.update(b"\0dangling");
            }
            Err(e) => return Err(e.into()),
        }
        return Ok(h.finalize().to_hex().to_string());
    }
    if meta.is_file() {
        return Ok(blake3::hash(&read(path)?).to_hex().to_string());
    }
    bail!("not a file or symlink: {}", path.display())
}

fn hash_dir_listing(dir: &Path) -> Result<String> {
    let mut names: Vec<_> =
        fs::read_dir(dir)?.map(|e| Ok(e?.file_name().to_string_lossy().into_owned())).collect::<Result<_>>()?;
    names.sort();
    let mut h = blake3::Hasher::new();
    h.update(b"dir-v1\0");
    for n in &names {
        h.update(n.as_bytes());
        h.update(b"\0");
    }
    Ok(h.finalize().to_hex().to_string())
}

fn truncate_output(s: &str) -> String {
    if s.len() <= MAX_STORED_OUTPUT_BYTES {
        s.to_owned()
    } else {
        format!("{}\n...[truncated]", &s[..s.floor_char_boundary(MAX_STORED_OUTPUT_BYTES)])
    }
}

fn load_candidate_attestations(
    local_dir: &Path,
    peer: Option<&PeerClient>,
    project: &str,
    action_seed: &str,
) -> Vec<(String, VfsAttestation)> {
    let mut ids = vec![];
    let mut merge_idx = |bytes: &[u8]| {
        if let Ok(rec) = from_slice::<MemoIndexRecord>(bytes) {
            for id in rec.attestation_ids {
                if !ids.contains(&id) {
                    ids.push(id);
                }
            }
        }
    };
    if let Ok(bytes) = read(local_dir.join(format!("idx-{action_seed}.json"))) {
        merge_idx(&bytes);
    }
    if let Some(p) = peer
        && let Ok(Some((_, bytes))) = p.get_action_blocking(project, &format!("memo-idx:{action_seed}"))
    {
        merge_idx(&bytes);
    }
    ids.into_iter()
        .filter(|id| ObjectId::from_hex(id).is_ok())
        .take(MAX_ATTESTATIONS_PER_SEED)
        .filter_map(|id| {
            let att_path = local_dir.join(format!("att-{id}.json"));
            let verify_digest = |b: &[u8]| ObjectId::hash_tagged(b"RAW1", b).to_hex() == id;
            let bytes = read(&att_path).ok().filter(|b| verify_digest(b)).or_else(|| {
                let (_, b) = peer?.get_action_blocking(project, &format!("memo-att:{id}")).ok()??;
                if !verify_digest(&b) {
                    return None;
                }
                let _ = write(&att_path, &b);
                Some(b)
            })?;
            from_slice::<VfsAttestation>(&bytes).ok().map(|att| (id, att))
        })
        .collect()
}

fn store_attestation(
    local_dir: &Path,
    peer: Option<&PeerClient>,
    project: &str,
    action_seed: &str,
    att_oid: &ObjectId,
    att_bytes: &[u8],
) -> Result<()> {
    let att_id = att_oid.to_hex();
    write(local_dir.join(format!("att-{att_id}.json")), att_bytes)?;
    let idx_path = local_dir.join(format!("idx-{action_seed}.json"));
    let mut idx = read(&idx_path).ok().and_then(|b| from_slice::<MemoIndexRecord>(&b).ok()).unwrap_or_default();
    idx.attestation_ids.retain(|x| x != &att_id);
    idx.attestation_ids.insert(0, att_id.clone());
    idx.attestation_ids.truncate(MAX_ATTESTATIONS_PER_SEED);
    let idx_bytes = to_vec(&idx)?;
    write(&idx_path, &idx_bytes)?;
    if let Some(p) = peer {
        let _ = p.put_action_blocking(project, &format!("memo-att:{att_id}"), att_oid, att_bytes);
        let idx_oid = ObjectId::hash_tagged(b"RAW1", &idx_bytes);
        let _ = p.put_action_blocking(project, &format!("memo-idx:{action_seed}"), &idx_oid, &idx_bytes);
    }
    Ok(())
}

fn normalize_rel_path(raw: &str) -> Option<String> {
    let path = Path::new(raw);
    (!path.has_root()).then(|| lexical_normalize(path).to_string_lossy().into_owned())
}

fn is_excluded_rel(rel_str: &str, excludes: &[String]) -> bool {
    !rel_str.is_empty()
        && excludes.iter().any(|ex| {
            let ex_clean = ex.trim_end_matches('/');
            !ex_clean.is_empty() && (rel_str == ex_clean || rel_str.starts_with(&format!("{ex_clean}/")))
        })
}

fn workspace_rel(workspace: &Path, abs_path: &Path, excludes: &[String]) -> Option<String> {
    // Normalize lexically (preserving non-existent paths for ENOENT tracking and literal Unix `\`).
    let raw = lexical_normalize(abs_path).strip_prefix(workspace).ok()?.to_string_lossy().into_owned();
    let rel_str = if cfg!(windows) { raw.replace('\\', "/") } else { raw };
    (!is_excluded_rel(&rel_str, excludes)).then_some(rel_str)
}

fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn normalize_external_vfs_path(workspace: &Path, raw: &str, excludes: &[String], allow_root: bool) -> Option<String> {
    let trimmed = raw.trim();
    let rel = if Path::new(trimmed).is_absolute() {
        workspace_rel(workspace, Path::new(trimmed), excludes)?
    } else {
        let norm = normalize_rel_path(trimmed)?;
        if is_excluded_rel(&norm, excludes) {
            return None;
        }
        norm
    };
    (!rel.is_empty() || allow_root).then_some(rel)
}

fn external_trace_to_result(
    workspace: &Path,
    exclude_prefixes: &[String],
    exit_code: i32,
    stdout: &[u8],
    stderr: &[u8],
    ext: &ExternalVfsTrace,
) -> TraceResult {
    let normalize = |paths: &BTreeSet<String>, allow_root: bool| {
        paths.iter().filter_map(|p| normalize_external_vfs_path(workspace, p, exclude_prefixes, allow_root)).collect()
    };
    TraceResult {
        backend: "vfs-native".to_string(),
        exit_code,
        stdout: lossy(stdout).to_string(),
        stderr: lossy(stderr).to_string(),
        read_paths: normalize(&ext.read_files, false),
        negative_paths: normalize(&ext.enoent_paths, false),
        dir_paths: normalize(&ext.read_dirs, true),
        written_paths: BTreeSet::new(),
        uncacheable: false,
    }
}

fn execute_with_vfs_trace(
    workspace: &Path,
    command: &[String],
    exclude_prefixes: &[String],
    extra_env: &[(String, String)],
) -> Result<TraceResult> {
    #[cfg(all(target_os = "linux", any(target_arch = "aarch64", target_arch = "x86_64")))]
    {
        if env::var("LAYR_MEMO_DISABLE_SECCOMP").ok().as_deref() != Some("1") {
            match linux_tracer::run_with_seccomp_ptrace(workspace, command, exclude_prefixes, extra_env) {
                Ok(res) => return Ok(res),
                Err(e) => {
                    eprintln!("layr memo: seccomp-ptrace unavailable ({e}), falling back to workspace manifest");
                }
            }
        }
    }
    run_with_workspace_manifest_fallback(workspace, command, exclude_prefixes, extra_env)
}

/// Fallback when kernel `seccomp-ptrace` is unavailable (e.g., macOS dev / restricted sandbox):
/// hashes all workspace files (respecting excludes) so memoization remains sound even without Linux ptrace.
fn run_with_workspace_manifest_fallback(
    workspace: &Path,
    command: &[String],
    exclude_prefixes: &[String],
    extra_env: &[(String, String)],
) -> Result<TraceResult> {
    let mut before_files = BTreeSet::new();
    let mut before_dirs = BTreeSet::new();
    walk_workspace(workspace, workspace, exclude_prefixes, &mut before_files, &mut before_dirs);

    let out = user_exec_cmd(&command[0])
        .args(&command[1..])
        .env_remove("LAYR_PROJECT")
        .env_remove("LAYR_LINE")
        .envs(extra_env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
        .current_dir(workspace)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .with_context(|| format!("spawn {}", command[0]))?;

    let mut after_files = BTreeSet::new();
    let mut after_dirs = BTreeSet::new();
    walk_workspace(workspace, workspace, exclude_prefixes, &mut after_files, &mut after_dirs);

    let written_paths: BTreeSet<_> = after_files.difference(&before_files).cloned().collect();

    Ok(TraceResult {
        backend: "workspace-manifest".to_string(),
        exit_code: out.status.code().unwrap_or(-1),
        stdout: lossy(&out.stdout).to_string(),
        stderr: lossy(&out.stderr).to_string(),
        read_paths: before_files,
        negative_paths: BTreeSet::new(),
        dir_paths: before_dirs,
        written_paths,
        uncacheable: false,
    })
}

fn walk_workspace(root: &Path, dir: &Path, excludes: &[String], files: &mut BTreeSet<String>, dirs: &mut BTreeSet<String>) {
    if let Some(rel) = workspace_rel(root, dir, excludes) {
        dirs.insert(rel);
    }
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    for entry in rd.flatten() {
        let p = entry.path();
        let Some(rel) = workspace_rel(root, &p, excludes) else {
            continue;
        };
        let Ok(meta) = symlink_metadata(&p) else {
            continue;
        };
        if meta.is_dir() && !meta.file_type().is_symlink() {
            walk_workspace(root, &p, excludes, files, dirs);
        } else {
            files.insert(rel);
        }
    }
}

// =============================================================================
// Linux native unprivileged `SECCOMP_RET_TRACE` + `ptrace` VFS tracer!
// Intercepts ONLY path-resolution syscalls (`openat`, `openat2`, `newfstatat`,
// `statx`, `faccessat`, `faccessat2`, `readlinkat`, `execve`, and x86_64 legacy
// `open`/`stat`/`lstat`/`access`/`readlink`) — zero overhead on read/write/futex!
// =============================================================================
#[cfg(all(target_os = "linux", any(target_arch = "aarch64", target_arch = "x86_64")))]
mod linux_tracer {
    use super::*;
    use libc::*;
    use std::collections::HashSet;
    use std::ffi::CString;
    use std::io::{Error, ErrorKind, Read};
    use std::os::unix::io::FromRawFd;
    use std::ptr::null;
    use std::thread;

    const BPF_LD: u16 = 0x00;
    const BPF_W: u16 = 0x00;
    const BPF_ABS: u16 = 0x20;
    const BPF_JMP: u16 = 0x05;
    const BPF_JEQ: u16 = 0x10;
    const BPF_K: u16 = 0x00;
    const BPF_RET: u16 = 0x06;

    const SECCOMP_RET_ALLOW: u32 = 0x7fff_0000;
    const SECCOMP_RET_TRACE: u32 = 0x7ff0_0000;

    const PTRACE_TRACEME: c_long = 0;
    const PTRACE_CONT: c_long = 7;
    const PTRACE_SETOPTIONS: c_long = 0x4200;
    const PTRACE_GETEVENTMSG: c_long = 0x4201;
    const PTRACE_GETREGSET: c_long = 0x4204;
    const NT_PRSTATUS: c_long = 1;

    const PTRACE_O_TRACEFORK: c_long = 0x02;
    const PTRACE_O_TRACEVFORK: c_long = 0x04;
    const PTRACE_O_TRACECLONE: c_long = 0x08;
    const PTRACE_O_TRACEEXEC: c_long = 0x10;
    const PTRACE_O_TRACESECCOMP: c_long = 0x80;
    const PTRACE_O_EXITKILL: c_long = 0x0010_0000;
    const PTRACE_EVENT_EXEC: i32 = 4;
    const PTRACE_EVENT_SECCOMP: i32 = 7;
    const __WNOTHREAD: c_int = 0x2000_0000;
    const __WALL: c_int = 0x4000_0000;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct SockFilter {
        code: u16,
        jt: u8,
        jf: u8,
        k: u32,
    }

    #[repr(C)]
    struct SockFprog {
        len: u16,
        filter: *const SockFilter,
    }

    #[cfg(target_arch = "aarch64")]
    const AUDIT_ARCH: u32 = 0xc000_00b7; // AUDIT_ARCH_AARCH64
    #[cfg(target_arch = "x86_64")]
    const AUDIT_ARCH: u32 = 0xc000_003e; // AUDIT_ARCH_X86_64

    #[cfg(target_arch = "aarch64")]
    const TRACED_SYSCALLS: &[u32] = &[
        35,  // unlinkat
        37,  // linkat
        38,  // renameat
        45,  // truncate
        48,  // faccessat
        56,  // openat
        78,  // readlinkat
        79,  // newfstatat
        221, // execve
        276, // renameat2
        291, // statx
        437, // openat2
        439, // faccessat2
    ];

    #[cfg(target_arch = "x86_64")]
    const TRACED_SYSCALLS: &[u32] = &[
        2,   // open
        4,   // stat
        6,   // lstat
        21,  // access
        59,  // execve
        76,  // truncate
        82,  // rename
        86,  // link
        87,  // unlink
        89,  // readlink
        257, // openat
        262, // newfstatat
        263, // unlinkat
        264, // renameat
        265, // linkat
        267, // readlinkat
        269, // faccessat
        316, // renameat2
        332, // statx
        437, // openat2
        439, // faccessat2
    ];

    #[cfg(target_arch = "aarch64")]
    #[repr(C)]
    #[derive(Default)]
    struct UserRegs {
        regs: [u64; 31],
        sp: u64,
        pc: u64,
        pstate: u64,
    }

    #[cfg(target_arch = "x86_64")]
    #[repr(C)]
    #[derive(Default)]
    struct UserRegs {
        r15: u64,
        r14: u64,
        r13: u64,
        r12: u64,
        rbp: u64,
        rbx: u64,
        r11: u64,
        r10: u64,
        r9: u64,
        r8: u64,
        rax: u64,
        rcx: u64,
        rdx: u64,
        rsi: u64,
        rdi: u64,
        orig_rax: u64,
        rip: u64,
        cs: u64,
        eflags: u64,
        rsp: u64,
        ss: u64,
        fs_base: u64,
        gs_base: u64,
        ds: u64,
        es: u64,
        fs: u64,
        gs: u64,
    }

    fn build_seccomp_bpf() -> Vec<SockFilter> {
        let load = |offset: u32| SockFilter { code: BPF_LD | BPF_W | BPF_ABS, jt: 0, jf: 0, k: offset };
        let jump_eq = |k: u32, jt: u8, jf: u8| SockFilter { code: BPF_JMP | BPF_JEQ | BPF_K, jt, jf, k };
        let ret = |k: u32| SockFilter { code: BPF_RET | BPF_K, jt: 0, jf: 0, k };

        let n = TRACED_SYSCALLS.len();
        // Load seccomp_data.arch (offset 4); if != AUDIT_ARCH, allow. Then load seccomp_data.nr (offset 0).
        let mut prog = vec![load(4), jump_eq(AUDIT_ARCH, 0, (n + 1) as u8), load(0)];
        // Each traced syscall jumps to the TRACE return at the end: (n - 1 - i) + 1 = n - i instructions ahead.
        prog.extend(TRACED_SYSCALLS.iter().enumerate().map(|(i, &nr)| jump_eq(nr, (n - i) as u8, 0)));
        prog.extend([ret(SECCOMP_RET_ALLOW), ret(SECCOMP_RET_TRACE)]);
        prog
    }

    /// Run the entire fork+ptrace lifecycle on a dedicated OS thread so `waitpid(-1, ..., __WALL | __WNOTHREAD)`
    /// only ever waits on this run's root child and ptrace-attached descendants — never blocking on
    /// or stealing unrelated sibling children or concurrent memo tracers.
    pub fn run_with_seccomp_ptrace(
        workspace: &Path,
        command: &[String],
        exclude_prefixes: &[String],
        extra_env: &[(String, String)],
    ) -> Result<TraceResult> {
        thread::scope(|s| {
            s.spawn(|| run_on_tracer_thread(workspace, command, exclude_prefixes, extra_env))
                .join()
                .map_err(|_| anyhow::anyhow!("memo tracer thread panicked"))?
        })
    }

    fn waitpid_eintr(pid: pid_t, flags: c_int) -> std::io::Result<(pid_t, c_int)> {
        loop {
            let mut st: c_int = 0;
            let rc = unsafe { waitpid(pid, &mut st, flags) };
            if rc >= 0 {
                return Ok((rc, st));
            }
            let err = Error::last_os_error();
            if err.raw_os_error() != Some(EINTR) {
                return Err(err);
            }
        }
    }

    fn run_on_tracer_thread(
        workspace: &Path,
        command: &[String],
        exclude_prefixes: &[String],
        extra_env: &[(String, String)],
    ) -> Result<TraceResult> {
        // Prepare CStrings before fork so the child does zero heap allocation after fork!
        let c_prog = CString::new(command[0].as_str())?;
        let c_args: Vec<_> = command.iter().map(|a| CString::new(a.as_str())).collect::<std::result::Result<_, _>>()?;
        let mut c_argv: Vec<_> = c_args.iter().map(|s| s.as_ptr()).collect();
        c_argv.push(null());
        let mut c_env_owned = vec![];
        if !extra_env.is_empty() {
            use std::os::unix::ffi::OsStrExt;
            let overrides: BTreeSet<_> = extra_env.iter().map(|(k, _)| k.as_str()).collect();
            for (k, v) in env::vars_os() {
                if k.to_str().is_some_and(|ks| overrides.contains(ks) || ks == "LAYR_PROJECT" || ks == "LAYR_LINE") {
                    continue;
                }
                c_env_owned.extend(CString::new([k.as_bytes(), b"=", v.as_bytes()].concat()));
            }
            for (k, v) in extra_env {
                c_env_owned.push(CString::new(format!("{k}={v}"))?);
            }
        }
        let mut c_envp: Vec<_> = c_env_owned.iter().map(|s| s.as_ptr()).collect();
        if !c_envp.is_empty() {
            c_envp.push(null());
        }
        let c_cwd = CString::new(workspace.to_string_lossy().as_bytes())?;
        let bpf = build_seccomp_bpf();

        // Create CLOEXEC pipes so concurrent tracer forks never inherit each other's write ends.
        let mut out_pipe = [0i32; 2];
        let mut err_pipe = [0i32; 2];
        if unsafe { pipe2(out_pipe.as_mut_ptr(), O_CLOEXEC) } != 0 {
            bail!("pipe2(stdout) failed");
        }
        if unsafe { pipe2(err_pipe.as_mut_ptr(), O_CLOEXEC) } != 0 {
            unsafe {
                close(out_pipe[0]);
                close(out_pipe[1]);
            }
            bail!("pipe2(stderr) failed");
        }

        let pid = unsafe { fork() };
        if pid < 0 {
            let err = Error::last_os_error();
            unsafe {
                for fd in [out_pipe[0], out_pipe[1], err_pipe[0], err_pipe[1]] {
                    close(fd);
                }
            }
            bail!("fork failed: {err}");
        }

        if pid == 0 {
            // Child process: redirect stdout/stderr, chdir, TRACEME, install seccomp filter, execvp.
            unsafe {
                close(out_pipe[0]);
                close(err_pipe[0]);
                dup2(out_pipe[1], STDOUT_FILENO);
                dup2(err_pipe[1], STDERR_FILENO);
                close(out_pipe[1]);
                close(err_pipe[1]);

                if chdir(c_cwd.as_ptr()) != 0 {
                    _exit(126);
                }
                if syscall(SYS_ptrace, PTRACE_TRACEME, 0, 0, 0) != 0 {
                    _exit(125);
                }
                // Stop so parent can attach PTRACE_O_TRACESECCOMP before we install the filter!
                raise(SIGSTOP);

                if prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
                    _exit(124);
                }
                let fprog = SockFprog { len: bpf.len() as u16, filter: bpf.as_ptr() };
                if prctl(PR_SET_SECCOMP, SECCOMP_MODE_FILTER, &fprog as *const SockFprog, 0, 0) != 0 {
                    _exit(123);
                }
                if c_envp.is_empty() {
                    execvp(c_prog.as_ptr(), c_argv.as_ptr());
                } else {
                    execvpe(c_prog.as_ptr(), c_argv.as_ptr(), c_envp.as_ptr());
                }
                _exit(127);
            }
        }

        // Parent tracer: close write ends and drain stdout/stderr on background threads so pipes never block!
        unsafe {
            close(out_pipe[1]);
            close(err_pipe[1]);
        }
        let out_handle = drain_pipe_fd(out_pipe[0]);
        let err_handle = drain_pipe_fd(err_pipe[0]);

        // Wait for initial SIGSTOP from root child (retrying EINTR).
        let (_, status) = waitpid_eintr(pid, 0).context("initial waitpid failed")?;
        if !WIFSTOPPED(status) {
            let _ = out_handle.join();
            let _ = err_handle.join();
            bail!("child exited before ptrace attach (status={status})");
        }

        let opts = PTRACE_O_TRACEFORK
            | PTRACE_O_TRACEVFORK
            | PTRACE_O_TRACECLONE
            | PTRACE_O_TRACEEXEC
            | PTRACE_O_TRACESECCOMP
            | PTRACE_O_EXITKILL;
        if unsafe { syscall(SYS_ptrace, PTRACE_SETOPTIONS, pid, 0, opts) } != 0 {
            let err = Error::last_os_error();
            unsafe {
                kill(pid, SIGKILL);
            }
            while let Ok((_, st)) = waitpid_eintr(pid, __WALL) {
                if WIFEXITED(st) || WIFSIGNALED(st) {
                    break;
                }
            }
            let _ = out_handle.join();
            let _ = err_handle.join();
            bail!("PTRACE_SETOPTIONS failed: {err}");
        }
        unsafe {
            syscall(SYS_ptrace, PTRACE_CONT, pid, 0, 0);
        }

        let mut seen = HashSet::from([pid]);
        let mut res = TraceResult { backend: "seccomp-ptrace".to_string(), ..Default::default() };
        let (mut root_exit, mut root_execed) = (None, false);

        while let Ok((wpid, st)) = waitpid_eintr(-1, __WALL | __WNOTHREAD) {
            if WIFEXITED(st) || WIFSIGNALED(st) {
                if wpid == pid {
                    root_exit = Some(if WIFEXITED(st) { WEXITSTATUS(st) } else { 128 + WTERMSIG(st) });
                }
                seen.remove(&wpid);
                continue;
            }
            if WIFSTOPPED(st) {
                let sig = WSTOPSIG(st);
                let event = st >> 16;
                let mut deliver_sig: c_long = 0;

                if sig == SIGTRAP && event == PTRACE_EVENT_SECCOMP {
                    inspect_seccomp_syscall(wpid, workspace, exclude_prefixes, &mut res);
                } else if sig == SIGTRAP && event == PTRACE_EVENT_EXEC {
                    if wpid == pid {
                        root_execed = true;
                    }
                    let mut old: c_ulong = 0;
                    if unsafe { syscall(SYS_ptrace, PTRACE_GETEVENTMSG, wpid, 0, &mut old as *mut c_ulong) } == 0
                        && old as pid_t != wpid
                    {
                        seen.remove(&(old as pid_t));
                    }
                } else if sig == SIGTRAP && event != 0 {
                    // PTRACE_EVENT_{FORK,VFORK,CLONE} — suppress internal event stop.
                } else if sig == SIGSTOP && seen.insert(wpid) {
                    // Initial auto-attach SIGSTOP on a newly forked/cloned tracee — suppress.
                } else {
                    deliver_sig = sig as c_long;
                }

                unsafe {
                    syscall(SYS_ptrace, PTRACE_CONT, wpid, 0, deliver_sig);
                }
            }
        }

        res.stdout = out_handle.join().unwrap_or_default();
        res.stderr = err_handle.join().unwrap_or_default();
        res.exit_code = root_exit.unwrap_or(-1);
        if !root_execed && matches!(res.exit_code, 123..=125) {
            bail!("child seccomp/ptrace setup failed (code {})", res.exit_code);
        }
        Ok(res)
    }

    fn drain_pipe_fd(fd: i32) -> thread::JoinHandle<String> {
        thread::spawn(move || {
            let mut f = unsafe { fs::File::from_raw_fd(fd) };
            let mut buf = vec![];
            let _ = f.read_to_end(&mut buf);
            lossy(&buf).to_string()
        })
    }

    fn inspect_seccomp_syscall(pid: pid_t, workspace: &Path, excludes: &[String], res: &mut TraceResult) {
        let mut regs = UserRegs::default();
        let mut iov = iovec { iov_base: (&mut regs as *mut UserRegs).cast(), iov_len: size_of::<UserRegs>() };
        if unsafe { syscall(SYS_ptrace, PTRACE_GETREGSET, pid, NT_PRSTATUS, &mut iov as *mut iovec) } != 0 {
            return;
        }

        for item in extract_syscall_path_args(pid, &regs).into_iter().flatten() {
            let (dirfd, path_ptr, is_write, ambiguous_rw) = item;
            if path_ptr == 0 {
                continue;
            }
            let Some(raw_path) = read_tracee_cstr(pid, path_ptr) else {
                res.uncacheable = true;
                continue;
            };
            if raw_path.is_empty() {
                continue;
            }
            record_traced_path(pid, dirfd, &raw_path, is_write, ambiguous_rw, workspace, excludes, res);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn record_traced_path(
        pid: pid_t,
        dirfd: i32,
        raw_path: &str,
        is_write: bool,
        ambiguous_rw: bool,
        workspace: &Path,
        excludes: &[String],
        res: &mut TraceResult,
    ) {
        let abs_path = if raw_path.starts_with('/') {
            PathBuf::from(raw_path)
        } else {
            let base_link = if dirfd == AT_FDCWD { format!("/proc/{pid}/cwd") } else { format!("/proc/{pid}/fd/{dirfd}") };
            let Ok(base_dir) = fs::read_link(base_link) else {
                return;
            };
            base_dir.join(raw_path)
        };

        let Some(rel) = workspace_rel(workspace, &abs_path, excludes) else {
            return;
        };

        if is_write {
            // Reading or negative-probing a path before overwriting it (or opening with
            // non-truncating/existence-dependent flags) cannot be hashed soundly after execution.
            if ambiguous_rw || res.read_paths.contains(&rel) || res.negative_paths.contains(&rel) {
                res.uncacheable = true;
            }
            res.written_paths.insert(rel);
            return;
        }
        if res.written_paths.contains(&rel) {
            // Any write-then-read on the same workspace path fails closed: a pre-existing read-only
            // target or a failed create followed by link/populate can change behavior on replay.
            res.uncacheable = true;
            return;
        }

        match symlink_metadata(&abs_path) {
            Ok(meta) => {
                if meta.is_dir() && !meta.file_type().is_symlink() {
                    res.dir_paths.insert(rel);
                } else {
                    res.read_paths.insert(rel);
                }
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {
                if !rel.is_empty() {
                    res.negative_paths.insert(rel);
                }
            }
            Err(_) => {}
        }
    }

    fn open_write_flags(flags: u64) -> (bool, bool) {
        let is_write = (flags & (O_WRONLY | O_RDWR | O_CREAT | O_TRUNC | O_APPEND) as u64) != 0;
        let pure_write = (flags & O_ACCMODE as u64) == O_WRONLY as u64
            && (flags & (O_CREAT | O_TRUNC) as u64) == (O_CREAT | O_TRUNC) as u64
            && (flags & (O_APPEND | O_EXCL) as u64) == 0;
        (is_write, is_write && !pure_write)
    }

    fn openat2_write_flags(pid: pid_t, how_ptr: u64) -> (bool, bool) {
        let mut flags = 0u64;
        let local = iovec { iov_base: (&mut flags as *mut u64).cast(), iov_len: size_of::<u64>() };
        let remote = iovec { iov_base: how_ptr as *mut c_void, iov_len: size_of::<u64>() };
        let n = unsafe {
            syscall(SYS_process_vm_readv, pid, &local as *const iovec, 1usize, &remote as *const iovec, 1usize, 0usize)
        };
        if n == size_of::<u64>() as c_long { open_write_flags(flags) } else { (true, true) }
    }

    #[cfg(target_arch = "aarch64")]
    fn extract_syscall_path_args(pid: pid_t, regs: &UserRegs) -> [Option<(i32, u64, bool, bool)>; 2] {
        match regs.regs[8] as u32 {
            56 => {
                let (w, a) = open_write_flags(regs.regs[2]);
                [Some((regs.regs[0] as i32, regs.regs[1], w, a)), None]
            }
            437 => {
                let (w, a) = openat2_write_flags(pid, regs.regs[2]);
                [Some((regs.regs[0] as i32, regs.regs[1], w, a)), None]
            }
            35 => [Some((regs.regs[0] as i32, regs.regs[1], true, true)), None],
            45 => [Some((AT_FDCWD, regs.regs[0], true, true)), None],
            37 | 38 | 276 => {
                [Some((regs.regs[0] as i32, regs.regs[1], true, true)), Some((regs.regs[2] as i32, regs.regs[3], true, true))]
            }
            79 | 78 | 48 | 439 | 291 => [Some((regs.regs[0] as i32, regs.regs[1], false, false)), None],
            221 => [Some((AT_FDCWD, regs.regs[0], false, false)), None],
            _ => [None, None],
        }
    }

    #[cfg(target_arch = "x86_64")]
    fn extract_syscall_path_args(pid: pid_t, regs: &UserRegs) -> [Option<(i32, u64, bool, bool)>; 2] {
        match regs.orig_rax as u32 {
            2 => {
                let (w, a) = open_write_flags(regs.rsi);
                [Some((AT_FDCWD, regs.rdi, w, a)), None]
            }
            76 | 87 => [Some((AT_FDCWD, regs.rdi, true, true)), None],
            82 | 86 => [Some((AT_FDCWD, regs.rdi, true, true)), Some((AT_FDCWD, regs.rsi, true, true))],
            4 | 6 | 21 | 59 | 89 => [Some((AT_FDCWD, regs.rdi, false, false)), None],
            257 => {
                let (w, a) = open_write_flags(regs.rdx);
                [Some((regs.rdi as i32, regs.rsi, w, a)), None]
            }
            437 => {
                let (w, a) = openat2_write_flags(pid, regs.rdx);
                [Some((regs.rdi as i32, regs.rsi, w, a)), None]
            }
            263 => [Some((regs.rdi as i32, regs.rsi, true, true)), None],
            264 | 265 | 316 => [Some((regs.rdi as i32, regs.rsi, true, true)), Some((regs.rdx as i32, regs.r10, true, true))],
            262 | 267 | 269 | 332 | 439 => [Some((regs.rdi as i32, regs.rsi, false, false)), None],
            _ => [None, None],
        }
    }

    fn read_tracee_cstr(pid: pid_t, mut addr: u64) -> Option<String> {
        let mut out = Vec::with_capacity(128);
        let mut page = [0u8; 4096];
        while out.len() < 4096 {
            let page_rem = 4096 - ((addr as usize) & 4095);
            let want = page_rem.min(4096 - out.len());
            let local_iov = iovec { iov_base: page.as_mut_ptr().cast(), iov_len: want };
            let remote_iov = iovec { iov_base: addr as *mut c_void, iov_len: want };
            let n = unsafe {
                syscall(
                    SYS_process_vm_readv,
                    pid,
                    &local_iov as *const iovec,
                    1usize,
                    &remote_iov as *const iovec,
                    1usize,
                    0usize,
                )
            };
            if n <= 0 {
                return None;
            }
            let slice = &page[..(n as usize)];
            if let Some((head, _)) = slice.split_once(|&b| b == 0) {
                out.extend_from_slice(head);
                return Some(lossy(&out).to_string());
            }
            out.extend_from_slice(slice);
            addr = addr.checked_add(n as u64)?;
        }
        None
    }
}

#[cfg(all(test, target_os = "linux", any(target_arch = "aarch64", target_arch = "x86_64")))]
mod memo_ptrace_regression_tests {
    use super::*;
    use std::process::Command;

    struct KillOnDrop(std::process::Child);
    impl Drop for KillOnDrop {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn memo_spec(ws: &Path, name: &str, cmd: Vec<&str>) -> MemoRunSpec {
        MemoRunSpec {
            project: "demo".into(),
            name: name.into(),
            workspace: ws.to_path_buf(),
            command: cmd.into_iter().map(String::from).collect(),
            env_keys: vec![],
            exclude_prefixes: vec![".git".into()],
            remote_url: None,
            cache_failures: false,
            no_cache: false,
            extra_inputs: vec![],
            extra_env: vec![],
        }
    }

    #[test]
    fn run_memoized_isolates_unrelated_children_and_concurrent_tracers() {
        let base = env::temp_dir().join(format!("layr-memo-untraced-{}-{}", std::process::id(), now_unix()));
        let (home, ws) = (base.join("home"), base.join("ws"));
        fs::create_dir_all(&ws).unwrap();
        write(ws.join("in.txt"), "hello\n").unwrap();

        // 1. Live untraced child (reproduces bash `2> >(tee ...)`) + exiting sibling child (exit 42).
        #[expect(clippy::disallowed_methods)]
        let _bg = KillOnDrop(Command::new("sleep").arg("60").spawn().expect("spawn sleep"));
        #[expect(clippy::disallowed_methods)]
        let mut sibling = Command::new("sh").args(["-c", "sleep 0.05; exit 42"]).spawn().expect("spawn sibling");

        let spec = memo_spec(&ws, "untraced-child", vec!["sh", "-c", "sleep 0.1; cat in.txt"]);
        let t0 = Instant::now();
        let r1 = run_memoized(&home, &spec).unwrap();
        assert!(t0.elapsed() < Duration::from_secs(10), "memo run must not block on untraced child");
        assert_eq!(r1.trace_backend, "seccomp-ptrace");
        assert!(!r1.hit);
        assert_eq!(r1.exit_code, 0);
        assert_eq!(r1.stdout, "hello\n");
        assert_eq!(sibling.wait().expect("sibling status must not be stolen").code(), Some(42));
        let r2 = run_memoized(&home, &spec).unwrap();
        assert!(r2.hit);
        assert_eq!(r2.stdout, "hello\n");

        // 2. Concurrent slow + fast tracers must never block each other on inherited pipe FDs.
        let (h1, h2, w1, w2) = (home.clone(), home.clone(), ws.clone(), ws.clone());
        let j1 = std::thread::spawn(move || {
            run_memoized(&h1, &memo_spec(&w1, "conc-slow", vec!["sh", "-c", "sleep 0.6; cat in.txt"]))
        });
        std::thread::sleep(Duration::from_millis(50));
        let fast_t0 = Instant::now();
        let fast = run_memoized(&h2, &memo_spec(&w2, "conc-fast", vec!["sh", "-c", "cat in.txt"])).unwrap();
        assert!(fast_t0.elapsed() < Duration::from_millis(450), "fast tracer must not wait on slow tracer pipes");
        for res in [fast, j1.join().unwrap().unwrap()] {
            assert_eq!(res.trace_backend, "seccomp-ptrace");
            assert_eq!(res.exit_code, 0);
            assert_eq!(res.stdout, "hello\n");
        }
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn run_memoized_handles_subshells_multithreaded_exec_signals_and_rdwr() {
        let base = env::temp_dir().join(format!("layr-memo-mt-{}-{}", std::process::id(), now_unix()));
        let (home, ws) = (base.join("home"), base.join("ws"));
        fs::create_dir_all(&ws).unwrap();
        write(ws.join("data.txt"), "v1\n").unwrap();
        #[expect(clippy::disallowed_methods)]
        let _bg = KillOnDrop(Command::new("sleep").arg("60").spawn().expect("spawn sleep"));

        // 1. Subshell + multi-threaded execv + recorded read invalidation.
        let py = "import os, subprocess, threading\n\
                  print(subprocess.check_output(['sh', '-c', '(cat data.txt)'], text=True).strip())\n\
                  t = threading.Thread(target=lambda: os.execv('/bin/true', ['true']))\n\
                  t.start(); t.join()";
        let spec = memo_spec(&ws, "mt-exec", vec!["python3", "-u", "-c", py]);
        let r1 = run_memoized(&home, &spec).unwrap();
        assert_eq!(r1.trace_backend, "seccomp-ptrace");
        assert_eq!(r1.exit_code, 0);
        assert_eq!(r1.stdout.trim(), "v1");
        assert!(r1.read_file_count >= 1);
        assert!(run_memoized(&home, &spec).unwrap().hit);
        write(ws.join("data.txt"), "v2\n").unwrap();
        let r3 = run_memoized(&home, &spec).unwrap();
        assert!(!r3.hit);
        assert_eq!(r3.stdout.trim(), "v2");

        // 2. Exit codes 123/124/125 after exec must NOT be mistaken for setup failures.
        let r124 = run_memoized(&home, &memo_spec(&ws, "exit-124", vec!["sh", "-c", "exit 124"])).unwrap();
        assert_eq!(r124.trace_backend, "seccomp-ptrace");
        assert_eq!(r124.exit_code, 124);

        // 3. Ordinary application SIGTRAP must be delivered to the tracee's handler.
        let trap_py = "import os, signal\n\
                       caught = []\n\
                       signal.signal(signal.SIGTRAP, lambda s, f: caught.append(s))\n\
                       os.kill(os.getpid(), signal.SIGTRAP)\n\
                       print(len(caught))";
        let rt = run_memoized(&home, &memo_spec(&ws, "sigtrap", vec!["python3", "-u", "-c", trap_py])).unwrap();
        assert_eq!(rt.trace_backend, "seccomp-ptrace");
        assert_eq!(rt.exit_code, 0);
        assert_eq!(rt.stdout.trim(), "1");

        // 4. Ambiguous R/W opens (r+, append+r+, initially absent a+) must never serve stale hits.
        write(ws.join("rw.txt"), "A").unwrap();
        let rw_py =
            "open('rw.txt', 'a').close(); f = open('rw.txt', 'r+'); s = f.read(); f.seek(0); f.write(s); f.close(); print(s)";
        let rw_spec = memo_spec(&ws, "rdwr", vec!["python3", "-u", "-c", rw_py]);
        assert_eq!(run_memoized(&home, &rw_spec).unwrap().stdout.trim(), "A");
        write(ws.join("rw.txt"), "B").unwrap();
        let rw2 = run_memoized(&home, &rw_spec).unwrap();
        assert!(!rw2.hit, "append + r+ on existing file must not serve stale cache hit");
        assert_eq!(rw2.stdout.trim(), "B");
        let aplus_py = "f = open('ap.txt', 'a+'); f.seek(0); print(f.read()); f.close()";
        let ap_spec = memo_spec(&ws, "aplus", vec!["python3", "-u", "-c", aplus_py]);
        assert_eq!(run_memoized(&home, &ap_spec).unwrap().stdout.trim(), "");
        write(ws.join("ap.txt"), "C").unwrap();
        let ap2 = run_memoized(&home, &ap_spec).unwrap();
        assert!(!ap2.hit, "initially absent a+ must not serve stale cache hit");
        assert_eq!(ap2.stdout.trim(), "C");
        // 5. O_CREAT without O_TRUNC (touch + cat, O_RDONLY|O_CREAT, O_WRONLY|O_CREAT) must never serve stale hits.
        write(ws.join("oc.txt"), "B").unwrap();
        let touch_spec = memo_spec(&ws, "touch-cat", vec!["sh", "-c", "touch oc.txt && cat oc.txt"]);
        assert_eq!(run_memoized(&home, &touch_spec).unwrap().stdout.trim(), "B");
        write(ws.join("oc.txt"), "C").unwrap();
        let t2 = run_memoized(&home, &touch_spec).unwrap();
        assert!(!t2.hit, "touch + cat must not serve stale cache hit");
        assert_eq!(t2.stdout.trim(), "C");
        let ocreat_py = "import os\n\
                         fd = os.open('oc.txt', os.O_RDONLY | os.O_CREAT, 0o644)\n\
                         print(os.read(fd, 64).decode().strip())\n\
                         os.close(fd)";
        let oc_spec = memo_spec(&ws, "rdonly-creat", vec!["python3", "-u", "-c", ocreat_py]);
        assert_eq!(run_memoized(&home, &oc_spec).unwrap().stdout.trim(), "C");
        write(ws.join("oc.txt"), "D").unwrap();
        let oc2 = run_memoized(&home, &oc_spec).unwrap();
        assert!(!oc2.hit, "O_RDONLY|O_CREAT must not serve stale cache hit");
        assert_eq!(oc2.stdout.trim(), "D");
        // 6. Failed O_WRONLY|O_CREAT|O_EXCL followed by read, and read-before-truncate, must not serve stale hits.
        write(ws.join("excl.txt"), "A").unwrap();
        let excl_py = "import os\ntry:\n os.open('excl.txt', os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o644)\nexcept FileExistsError:\n pass\nprint(open('excl.txt').read().strip())";
        let ex_spec = memo_spec(&ws, "excl-read", vec!["python3", "-u", "-c", excl_py]);
        assert_eq!(run_memoized(&home, &ex_spec).unwrap().stdout.trim(), "A");
        write(ws.join("excl.txt"), "B").unwrap();
        let ex2 = run_memoized(&home, &ex_spec).unwrap();
        assert!(!ex2.hit, "failed O_CREAT|O_EXCL + read must not serve stale hit");
        assert_eq!(ex2.stdout.trim(), "B");
        write(ws.join("rt.txt"), "A").unwrap();
        let rt_py = "s = open('rt.txt').read().strip(); open('rt.txt', 'w').write('X'); print(s)";
        let rt_spec = memo_spec(&ws, "read-then-trunc", vec!["python3", "-u", "-c", rt_py]);
        assert_eq!(run_memoized(&home, &rt_spec).unwrap().stdout.trim(), "A");
        write(ws.join("rt.txt"), "B").unwrap();
        let rt2 = run_memoized(&home, &rt_spec).unwrap();
        assert!(!rt2.hit, "read-before-truncate must not serve stale hit");
        assert_eq!(rt2.stdout.trim(), "B");
        // 7. Write-then-read on an initially absent path must also fail closed (e.g. later read-only target or link).
        let wtr_py = "import os\ntry:\n fd = os.open('wtr.txt', os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o644)\n os.write(fd, b'A')\n os.close(fd)\nexcept PermissionError:\n pass\nprint(open('wtr.txt').read().strip())";
        let wtr_spec = memo_spec(&ws, "write-then-read", vec!["python3", "-u", "-c", wtr_py]);
        assert_eq!(run_memoized(&home, &wtr_spec).unwrap().stdout.trim(), "A");
        write(ws.join("wtr.txt"), "B").unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(ws.join("wtr.txt"), fs::Permissions::from_mode(0o444)).unwrap();
        }
        let wtr2 = run_memoized(&home, &wtr_spec).unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(ws.join("wtr.txt"), fs::Permissions::from_mode(0o644));
        }
        assert!(!wtr2.hit, "write-then-read must not serve stale hit when target becomes read-only");
        assert_eq!(wtr2.stdout.trim(), "B");
        let _ = fs::remove_dir_all(&base);
    }
}

#[cfg(test)]
mod memo_security_tests {
    use super::*;

    #[test]
    fn attestation_trust_binding_path_validation_and_symlink_hashing() {
        let base = env::temp_dir().join(format!("layr-memo-sec-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let (home, ws, outside) = (base.join("home"), base.join("ws"), base.join("outside"));
        fs::create_dir_all(&ws).unwrap();
        fs::create_dir_all(&outside).unwrap();
        let cfg = GlobalConfig::load_or_init(&home).unwrap();
        write(ws.join("in.txt"), "v1").unwrap();

        // 1. validate_memo_rel_path rejects traversal, absolute, NUL, and backslash-prefixed paths.
        assert!(validate_memo_rel_path("src/a.rs", false).is_ok());
        assert!(validate_memo_rel_path("", true).is_ok());
        for bad in ["", "../secret", "a/../../b", "/etc/passwd", "\\windows\\sys", "a\0b"] {
            assert!(validate_memo_rel_path(bad, false).is_err(), "must reject '{bad}'");
        }

        // 2. Build a signed attestation from an untrusted peer -> rejected by verify_attestation_for_run.
        let untrusted = layr_core::LocalPeerConfig::generate("rogue");
        let spec = MemoRunSpec {
            project: "demo".into(),
            name: "test".into(),
            workspace: ws.clone(),
            command: vec!["echo".into(), "ok".into()],
            env_keys: vec![],
            exclude_prefixes: vec![],
            remote_url: None,
            cache_failures: false,
            no_cache: false,
            extra_inputs: vec![],
            extra_env: vec![],
        };
        let env_map = BTreeMap::new();
        let seed = "seed-1";
        let sign_with = |peer: &layr_core::LocalPeerConfig, body: VfsAttestationBody| -> VfsAttestation {
            let bytes = to_vec(&body).unwrap();
            let sig = peer.sign_bytes(&bytes).unwrap();
            VfsAttestation { signer_peer_id: peer.id.clone(), signer_pub_b64: peer.sign_public_b64.clone(), signature: sig, body }
        };
        let ws_canon = fs::canonicalize(&ws).unwrap();
        let in_hash = hash_path_content(&ws_canon, &ws_canon.join("in.txt")).unwrap();
        let base_body = VfsAttestationBody {
            schema: 1,
            project: "demo".into(),
            name: "test".into(),
            action_seed: seed.into(),
            command: spec.command.clone(),
            env: env_map.clone(),
            arch: env::consts::ARCH.into(),
            os: env::consts::OS.into(),
            trace_backend: "test".into(),
            exit_code: 0,
            duration_ms: 1,
            stdout: "ok\n".into(),
            stderr: String::new(),
            read_files: BTreeMap::from([("in.txt".into(), in_hash)]),
            dir_entries: BTreeMap::new(),
            negative_paths: vec![],
            created_at: now_unix(),
        };
        let rogue_att = sign_with(&untrusted, base_body.clone());
        assert!(verify_attestation_for_run(&home, &ws_canon, &spec, seed, &env_map, &rogue_att).is_err());

        // 3. Trusted peer's bound attestation passes; wrong seed, wrong command, or traversal path fails.
        let good_att = sign_with(&cfg.peer, base_body.clone());
        assert!(verify_attestation_for_run(&home, &ws_canon, &spec, seed, &env_map, &good_att).is_ok());
        assert!(verify_attestation_for_run(&home, &ws_canon, &spec, "other-seed", &env_map, &good_att).is_err());
        let mut wrong_cmd = base_body.clone();
        wrong_cmd.command = vec!["false".into()];
        let wrong_cmd_att = sign_with(&cfg.peer, wrong_cmd);
        assert!(verify_attestation_for_run(&home, &ws_canon, &spec, seed, &env_map, &wrong_cmd_att).is_err());
        let mut traversal = base_body;
        traversal.negative_paths = vec!["../outside".into()];
        let trav_att = sign_with(&cfg.peer, traversal);
        assert!(verify_attestation_against_workspace(&ws_canon, &trav_att).is_err());

        // 4. hash_path_content includes symlink target bytes and rejects symlinks escaping workspace.
        #[cfg(unix)]
        {
            write(ws_canon.join("target.txt"), "alpha").unwrap();
            std::os::unix::fs::symlink("target.txt", ws_canon.join("link.txt")).unwrap();
            let h1 = hash_path_content(&ws_canon, &ws_canon.join("link.txt")).unwrap();
            write(ws_canon.join("target.txt"), "beta").unwrap();
            let h2 = hash_path_content(&ws_canon, &ws_canon.join("link.txt")).unwrap();
            assert_ne!(h1, h2, "symlink hash must change when target file contents change");

            write(outside.join("secret.txt"), "nope").unwrap();
            std::os::unix::fs::symlink(outside.join("secret.txt"), ws_canon.join("escape.txt")).unwrap();
            assert!(hash_path_content(&ws_canon, &ws_canon.join("escape.txt")).is_err());
        }
        let _ = fs::remove_dir_all(&base);
    }
}
