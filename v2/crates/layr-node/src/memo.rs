//! Phase 3A: Sound VFS Memoization (`layr memo run`) with kernel-enforced syscall path tracing
//! (`SECCOMP_RET_TRACE` + `ptrace` on Linux aarch64/x86_64 — zero privileges required, <2% overhead),
//! negative-lookup (`ENOENT`) & directory-listing soundness, and Ed25519 cryptographic attestation
//! (`attestation: PASS`) persisted locally and on `layr-peer` (`layr-cache-0`).

use anyhow::{bail, Context, Result};
use layr_core::{now_unix, verify_peer_signature, GlobalConfig};
use layr_net::{PeerClient, RemoteTransport};
use layr_objects::ObjectId;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Instant;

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

/// Canonical alias for a signed VFS memoization manifest.
pub type MemoManifest = VfsAttestation;

/// Canonical alias for a memoized execution outcome.
pub type MemoRunOutcome = MemoRunReport;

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
}

pub fn run_memoized(layr_home: &Path, spec: &MemoRunSpec) -> Result<MemoRunReport> {
    run_memoized_with_vfs_trace(layr_home, spec, None)
}

/// Convenience wrapper for VFS-native memoized runs using a strongly-typed closure.
pub fn run_memoized_from_external_trace<F>(
    layr_home: &Path,
    spec: &MemoRunSpec,
    trace_provider: F,
) -> Result<MemoRunOutcome>
where
    F: Fn() -> Result<(i32, Vec<u8>, Vec<u8>, ExternalVfsTrace)>,
{
    run_memoized_with_vfs_trace(layr_home, spec, Some(&trace_provider))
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
) -> Result<MemoRunOutcome> {
    let t0 = Instant::now();
    if spec.command.is_empty() {
        bail!("layr memo run requires a command after `--`");
    }
    let workspace = fs::canonicalize(&spec.workspace)
        .with_context(|| format!("canonicalize workspace {}", spec.workspace.display()))?;
    let cfg = GlobalConfig::load_or_init(layr_home)?;

    let mut env_with_home = vec![("LAYR_HOME".to_string(), layr_home.to_string_lossy().into_owned())];
    env_with_home.extend(spec.extra_env.iter().cloned());
    let override_map: BTreeMap<&str, &str> = env_with_home.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    let mut env_map = BTreeMap::new();
    for k in &spec.env_keys {
        if let Some(v) = override_map.get(k.as_str()) {
            env_map.insert(k.clone(), (*v).to_string());
        } else if k != "LAYR_PROJECT" && k != "LAYR_LINE" && let Ok(v) = std::env::var(k) {
            env_map.insert(k.clone(), v);
        }
    }

    let action_seed = compute_action_seed(
        &spec.project,
        &spec.name,
        &spec.command,
        &env_map,
        std::env::consts::ARCH,
        std::env::consts::OS,
    );

    let peer_client = resolve_peer_client(spec.remote_url.as_deref(), &cfg);
    let local_store_dir = layr_home.join("memo_cache");
    fs::create_dir_all(&local_store_dir)?;

    // 1. Lookup existing attestations for `action_seed` and verify Ed25519 + reads + ENOENT + dirs!
    let mut last_miss_reason: Option<String> = None;
    if !spec.no_cache {
        let candidates = load_candidate_attestations(
            &local_store_dir,
            peer_client.as_ref(),
            &spec.project,
            &action_seed,
        );
        for (att_id, att) in candidates {
            match verify_attestation_against_workspace(&workspace, &att) {
                Ok(()) => {
                    return Ok(MemoRunReport {
                        hit: true,
                        attestation_verified: true,
                        signer_peer_id: att.signer_peer_id,
                        trace_backend: att.body.trace_backend,
                        action_seed,
                        attestation_id: att_id,
                        exit_code: att.body.exit_code,
                        elapsed_ms: t0.elapsed().as_millis() as u64,
                        original_duration_ms: att.body.duration_ms,
                        read_file_count: att.body.read_files.len(),
                        negative_path_count: att.body.negative_paths.len(),
                        dir_count: att.body.dir_entries.len(),
                        miss_reason: None,
                        stdout: att.body.stdout,
                        stderr: att.body.stderr,
                    });
                }
                Err(reason) => {
                    last_miss_reason = Some(reason);
                }
            }
        }
    } else {
        last_miss_reason = Some("bypassed via --no-cache".to_string());
    }

    // 2. Cache MISS: run via VFS-native external trace provider (if supplied) or kernel VFS tracer!
    let exec_start = Instant::now();
    let traced = if let Some(provider) = trace_provider {
        let (exit_code, stdout_bytes, stderr_bytes, ext_trace) = provider()?;
        external_trace_to_result(
            &workspace,
            &spec.exclude_prefixes,
            exit_code,
            stdout_bytes,
            stderr_bytes,
            ext_trace,
        )
    } else {
        execute_with_vfs_trace(&workspace, &spec.command, &spec.exclude_prefixes, &env_with_home)?
    };
    let exec_ms = exec_start.elapsed().as_millis() as u64;

    // Combine explicit extra inputs + traced reads, excluding outputs written by the command itself.
    let mut read_candidates: Vec<String> = traced
        .read_paths
        .iter()
        .filter(|p| !traced.written_paths.contains(*p))
        .cloned()
        .collect();
    for extra in &spec.extra_inputs {
        if let Some(rel) = normalize_rel_path(extra) {
            if !read_candidates.contains(&rel) {
                read_candidates.push(rel);
            }
        }
    }

    // Hash all read files in parallel with rayon + blake3.
    let hashed_reads: Vec<(String, String)> = read_candidates
        .par_iter()
        .filter_map(|rel| {
            let full = workspace.join(rel);
            hash_path_content(&full).ok().map(|h| (rel.clone(), h))
        })
        .collect();
    let mut read_files = BTreeMap::new();
    for (k, v) in hashed_reads {
        read_files.insert(k, v);
    }

    // Negative lookups: exclude anything the command itself created during execution.
    let negative_paths: Vec<String> = traced
        .negative_paths
        .into_iter()
        .filter(|p| !traced.written_paths.contains(p) && !workspace.join(p).exists())
        .collect();

    // Directory listings (sorted entry names hash) for sound `readdir`/`glob` invalidation.
    let dir_vec: Vec<String> = traced.dir_paths.into_iter().collect();
    let hashed_dirs: Vec<(String, String)> = dir_vec
        .par_iter()
        .filter_map(|rel| {
            let full = if rel.is_empty() {
                workspace.clone()
            } else {
                workspace.join(rel)
            };
            hash_dir_listing(&full).ok().map(|h| (rel.clone(), h))
        })
        .collect();
    let mut dir_entries = BTreeMap::new();
    for (k, v) in hashed_dirs {
        dir_entries.insert(k, v);
    }

    let body = VfsAttestationBody {
        schema: 1,
        project: spec.project.clone(),
        name: spec.name.clone(),
        action_seed: action_seed.clone(),
        command: spec.command.clone(),
        env: env_map,
        arch: std::env::consts::ARCH.to_string(),
        os: std::env::consts::OS.to_string(),
        trace_backend: traced.backend.clone(),
        read_files,
        negative_paths,
        dir_entries,
        exit_code: traced.exit_code,
        duration_ms: exec_ms,
        stdout: truncate_output(&traced.stdout),
        stderr: truncate_output(&traced.stderr),
        created_at: now_unix(),
    };

    let canonical = serde_json::to_vec(&body)?;
    let signature = cfg.peer.sign_bytes(&canonical)?;
    let att = VfsAttestation {
        body,
        signer_peer_id: cfg.peer.id.clone(),
        signer_pub_b64: cfg.peer.sign_public_b64.clone(),
        signature,
    };
    let att_bytes = serde_json::to_vec(&att)?;
    let att_oid = ObjectId::hash_tagged(b"RAW1", &att_bytes);
    let att_id = att_oid.to_hex();

    if att.body.exit_code == 0 || spec.cache_failures {
        let _ = store_attestation(
            &local_store_dir,
            peer_client.as_ref(),
            &spec.project,
            &action_seed,
            &att_oid,
            &att_bytes,
        );
    }

    Ok(MemoRunReport {
        hit: false,
        attestation_verified: true,
        signer_peer_id: att.signer_peer_id,
        trace_backend: traced.backend,
        action_seed,
        attestation_id: att_id,
        exit_code: att.body.exit_code,
        elapsed_ms: t0.elapsed().as_millis() as u64,
        original_duration_ms: exec_ms,
        read_file_count: att.body.read_files.len(),
        negative_path_count: att.body.negative_paths.len(),
        dir_count: att.body.dir_entries.len(),
        miss_reason: last_miss_reason.or_else(|| Some("cold cache".to_string())),
        stdout: traced.stdout,
        stderr: traced.stderr,
    })
}

pub fn verify_attestation_against_workspace(
    workspace: &Path,
    att: &VfsAttestation,
) -> std::result::Result<(), String> {
    // 1. Cryptographic Ed25519 attestation verification
    let canonical = serde_json::to_vec(&att.body).map_err(|e| format!("serialize body: {e}"))?;
    let sig_ok = verify_peer_signature(&att.signer_pub_b64, &canonical, &att.signature)
        .map_err(|e| format!("signature error: {e}"))?;
    if !sig_ok {
        return Err("Ed25519 signature verification FAILED".to_string());
    }

    // 2. Verify every negative lookup (`ENOENT`) is STILL absent!
    for neg in &att.body.negative_paths {
        let full = workspace.join(neg);
        if fs::symlink_metadata(&full).is_ok() {
            return Err(format!("ENOENT path now exists: {neg}"));
        }
    }

    // 3. Verify every traced read file still exists and matches exact BLAKE3 content hash!
    let reads: Vec<(&String, &String)> = att.body.read_files.iter().collect();
    let mismatch = reads.par_iter().find_map_any(|(rel, expected_hash)| {
        let full = workspace.join(rel);
        match hash_path_content(&full) {
            Ok(actual) if actual == **expected_hash => None,
            Ok(_) => Some(format!("modified read input: {rel}")),
            Err(_) => Some(format!("missing read input: {rel}")),
        }
    });
    if let Some(reason) = mismatch {
        return Err(reason);
    }

    // 4. Verify every traced directory listing still has the exact same set of entries!
    let dirs: Vec<(&String, &String)> = att.body.dir_entries.iter().collect();
    let dir_mismatch = dirs.par_iter().find_map_any(|(rel, expected_hash)| {
        let full = if rel.is_empty() {
            workspace.to_path_buf()
        } else {
            workspace.join(rel)
        };
        match hash_dir_listing(&full) {
            Ok(actual) if actual == **expected_hash => None,
            Ok(_) => Some(format!("directory entries changed: {}", if rel.is_empty() { "." } else { rel })),
            Err(_) => Some(format!("directory missing: {}", if rel.is_empty() { "." } else { rel })),
        }
    });
    if let Some(reason) = dir_mismatch {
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
    h.update(b"layr-memo-v1\0");
    h.update(project.as_bytes());
    h.update(b"\0");
    h.update(name.as_bytes());
    h.update(b"\0");
    h.update(arch.as_bytes());
    h.update(b"\0");
    h.update(os.as_bytes());
    h.update(b"\0");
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

fn hash_path_content(path: &Path) -> Result<String> {
    let meta = fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() {
        let target = fs::read_link(path)?;
        let mut h = blake3::Hasher::new();
        h.update(b"symlink\0");
        h.update(target.to_string_lossy().as_bytes());
        return Ok(h.finalize().to_hex().to_string());
    }
    if meta.is_file() {
        let bytes = fs::read(path)?;
        return Ok(blake3::hash(&bytes).to_hex().to_string());
    }
    bail!("not a file or symlink: {}", path.display())
}

fn hash_dir_listing(dir: &Path) -> Result<String> {
    let mut names: Vec<String> = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        names.push(entry.file_name().to_string_lossy().to_string());
    }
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
        return s.to_string();
    }
    let end = s.floor_char_boundary(MAX_STORED_OUTPUT_BYTES);
    format!("{}\n...[truncated]", &s[..end])
}

fn resolve_peer_client(remote_url: Option<&str>, cfg: &GlobalConfig) -> Option<PeerClient> {
    let raw = remote_url?;
    let transport = RemoteTransport::parse(raw).ok()?;
    match transport {
        RemoteTransport::Peer { base_url } | RemoteTransport::LayrCloud { base_url } => {
            PeerClient::new_with_timeout(
                base_url,
                cfg.peer.clone(),
                std::time::Duration::from_secs(10),
            )
            .ok()
        }
        _ => None,
    }
}

fn load_candidate_attestations(
    local_dir: &Path,
    peer: Option<&PeerClient>,
    project: &str,
    action_seed: &str,
) -> Vec<(String, VfsAttestation)> {
    let mut ids: Vec<String> = Vec::new();
    let idx_key = format!("memo-idx:{action_seed}");

    // Local index
    let local_idx_path = local_dir.join(format!("idx-{action_seed}.json"));
    if let Ok(bytes) = fs::read(&local_idx_path) {
        if let Ok(rec) = serde_json::from_slice::<MemoIndexRecord>(&bytes) {
            for id in rec.attestation_ids {
                if !ids.contains(&id) {
                    ids.push(id);
                }
            }
        }
    }

    // Remote peer action-cache index (`layr-cache-0`)
    if let Some(p) = peer {
        if let Ok(Some((_oid, bytes))) = p.get_action_blocking(project, &idx_key) {
            if let Ok(rec) = serde_json::from_slice::<MemoIndexRecord>(&bytes) {
                for id in rec.attestation_ids {
                    if !ids.contains(&id) {
                        ids.push(id);
                    }
                }
            }
        }
    }

    let mut out = Vec::new();
    for id in ids.into_iter().take(MAX_ATTESTATIONS_PER_SEED) {
        let att_path = local_dir.join(format!("att-{id}.json"));
        let bytes = if let Ok(b) = fs::read(&att_path) {
            Some(b)
        } else if let Some(p) = peer {
            let att_key = format!("memo-att:{id}");
            p.get_action_blocking(project, &att_key)
                .ok()
                .flatten()
                .map(|(_, b)| {
                    let _ = fs::write(&att_path, &b);
                    b
                })
        } else {
            None
        };
        if let Some(b) = bytes {
            if let Ok(att) = serde_json::from_slice::<VfsAttestation>(&b) {
                out.push((id, att));
            }
        }
    }
    out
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
    fs::write(local_dir.join(format!("att-{att_id}.json")), att_bytes)?;

    let idx_path = local_dir.join(format!("idx-{action_seed}.json"));
    let mut idx = fs::read(&idx_path)
        .ok()
        .and_then(|b| serde_json::from_slice::<MemoIndexRecord>(&b).ok())
        .unwrap_or_default();
    idx.attestation_ids.retain(|x| x != &att_id);
    idx.attestation_ids.insert(0, att_id.clone());
    idx.attestation_ids.truncate(MAX_ATTESTATIONS_PER_SEED);
    let idx_bytes = serde_json::to_vec(&idx)?;
    fs::write(&idx_path, &idx_bytes)?;

    if let Some(p) = peer {
        let att_key = format!("memo-att:{att_id}");
        let _ = p.put_action_blocking(project, &att_key, att_oid, att_bytes);

        let idx_key = format!("memo-idx:{action_seed}");
        let idx_oid = ObjectId::hash_tagged(b"RAW1", &idx_bytes);
        let _ = p.put_action_blocking(project, &idx_key, &idx_oid, &idx_bytes);
    }
    Ok(())
}

fn normalize_rel_path(raw: &str) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    for comp in Path::new(raw).components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                parts.pop();
            }
            Component::Normal(s) => parts.push(s.to_string_lossy().to_string()),
            Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    Some(parts.join("/"))
}

fn workspace_rel(workspace: &Path, abs_path: &Path, excludes: &[String]) -> Option<String> {
    // Normalize lexically (preserving non-existent paths for ENOENT tracking!)
    let norm = lexical_normalize(abs_path);
    let rel = norm.strip_prefix(workspace).ok()?;
    let rel_str = rel.to_string_lossy().replace('\\', "/");
    if rel_str.is_empty() {
        return Some(String::new());
    }
    for ex in excludes {
        let ex_clean = ex.trim_end_matches('/');
        if !ex_clean.is_empty()
            && (rel_str == ex_clean || rel_str.starts_with(&format!("{ex_clean}/")))
        {
            return None;
        }
    }
    Some(rel_str)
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

fn normalize_external_vfs_path(
    workspace: &Path,
    raw: &str,
    excludes: &[String],
    allow_root: bool,
) -> Option<String> {
    let trimmed = raw.trim();
    let rel = if Path::new(trimmed).is_absolute() {
        workspace_rel(workspace, Path::new(trimmed), excludes)?
    } else {
        let norm = normalize_rel_path(trimmed)?;
        if !norm.is_empty() {
            for ex in excludes {
                let ex_clean = ex.trim_end_matches('/');
                if !ex_clean.is_empty()
                    && (norm == ex_clean || norm.starts_with(&format!("{ex_clean}/")))
                {
                    return None;
                }
            }
        }
        norm
    };
    if rel.is_empty() && !allow_root {
        return None;
    }
    Some(rel)
}

fn external_trace_to_result(
    workspace: &Path,
    exclude_prefixes: &[String],
    exit_code: i32,
    stdout_bytes: Vec<u8>,
    stderr_bytes: Vec<u8>,
    ext: ExternalVfsTrace,
) -> TraceResult {
    let read_paths = ext
        .read_files
        .iter()
        .filter_map(|p| normalize_external_vfs_path(workspace, p, exclude_prefixes, false))
        .collect();
    let negative_paths = ext
        .enoent_paths
        .iter()
        .filter_map(|p| normalize_external_vfs_path(workspace, p, exclude_prefixes, false))
        .collect();
    let dir_paths = ext
        .read_dirs
        .iter()
        .filter_map(|p| normalize_external_vfs_path(workspace, p, exclude_prefixes, true))
        .collect();
    TraceResult {
        backend: "vfs-native".to_string(),
        exit_code,
        stdout: String::from_utf8_lossy(&stdout_bytes).to_string(),
        stderr: String::from_utf8_lossy(&stderr_bytes).to_string(),
        read_paths,
        negative_paths,
        dir_paths,
        written_paths: BTreeSet::new(),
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
        if std::env::var("LAYR_MEMO_DISABLE_SECCOMP").ok().as_deref() != Some("1") {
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

    let out = Command::new(&command[0])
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

    let written_paths: BTreeSet<String> = after_files.difference(&before_files).cloned().collect();

    Ok(TraceResult {
        backend: "workspace-manifest".to_string(),
        exit_code: out.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&out.stdout).to_string(),
        stderr: String::from_utf8_lossy(&out.stderr).to_string(),
        read_paths: before_files,
        negative_paths: BTreeSet::new(),
        dir_paths: before_dirs,
        written_paths,
    })
}

fn walk_workspace(
    root: &Path,
    dir: &Path,
    excludes: &[String],
    files: &mut BTreeSet<String>,
    dirs: &mut BTreeSet<String>,
) {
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
        let Ok(meta) = fs::symlink_metadata(&p) else {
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
    use std::collections::HashSet;
    use std::ffi::CString;
    use std::io::Read;
    use std::os::unix::io::FromRawFd;

    const BPF_LD: u16 = 0x00;
    const BPF_W: u16 = 0x00;
    const BPF_ABS: u16 = 0x20;
    const BPF_JMP: u16 = 0x05;
    const BPF_JEQ: u16 = 0x10;
    const BPF_K: u16 = 0x00;
    const BPF_RET: u16 = 0x06;

    const SECCOMP_RET_ALLOW: u32 = 0x7fff_0000;
    const SECCOMP_RET_TRACE: u32 = 0x7ff0_0000;

    const PTRACE_TRACEME: libc::c_long = 0;
    const PTRACE_CONT: libc::c_long = 7;
    const PTRACE_SETOPTIONS: libc::c_long = 0x4200;
    const PTRACE_GETREGSET: libc::c_long = 0x4204;
    const NT_PRSTATUS: libc::c_long = 1;

    const PTRACE_O_TRACEFORK: libc::c_long = 0x02;
    const PTRACE_O_TRACEVFORK: libc::c_long = 0x04;
    const PTRACE_O_TRACECLONE: libc::c_long = 0x08;
    const PTRACE_O_TRACEEXEC: libc::c_long = 0x10;
    const PTRACE_O_TRACESECCOMP: libc::c_long = 0x80;
    const PTRACE_EVENT_SECCOMP: i32 = 7;
    const __WALL: libc::c_int = 0x4000_0000;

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
        48,  // faccessat
        56,  // openat
        78,  // readlinkat
        79,  // newfstatat
        221, // execve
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
        89,  // readlink
        257, // openat
        262, // newfstatat
        267, // readlinkat
        269, // faccessat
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
        let mut prog = Vec::new();
        // Load seccomp_data.arch (offset 4); if != AUDIT_ARCH, allow.
        prog.push(SockFilter {
            code: BPF_LD | BPF_W | BPF_ABS,
            jt: 0,
            jf: 0,
            k: 4,
        });
        let allow_idx_from_arch = (TRACED_SYSCALLS.len() + 1) as u8;
        prog.push(SockFilter {
            code: BPF_JMP | BPF_JEQ | BPF_K,
            jt: 0,
            jf: allow_idx_from_arch,
            k: AUDIT_ARCH,
        });
        // Load seccomp_data.nr (offset 0)
        prog.push(SockFilter {
            code: BPF_LD | BPF_W | BPF_ABS,
            jt: 0,
            jf: 0,
            k: 0,
        });
        // For each traced syscall, jump to TRACE return instruction at the end.
        let n = TRACED_SYSCALLS.len();
        for (i, &nr) in TRACED_SYSCALLS.iter().enumerate() {
            // Distance from next instruction to TRACE is (n - 1 - i) + 1 = n - i
            let jt = (n - i) as u8;
            prog.push(SockFilter {
                code: BPF_JMP | BPF_JEQ | BPF_K,
                jt,
                jf: 0,
                k: nr,
            });
        }
        // Default: ALLOW
        prog.push(SockFilter {
            code: BPF_RET | BPF_K,
            jt: 0,
            jf: 0,
            k: SECCOMP_RET_ALLOW,
        });
        // Match: TRACE
        prog.push(SockFilter {
            code: BPF_RET | BPF_K,
            jt: 0,
            jf: 0,
            k: SECCOMP_RET_TRACE,
        });
        prog
    }

    pub fn run_with_seccomp_ptrace(
        workspace: &Path,
        command: &[String],
        exclude_prefixes: &[String],
        extra_env: &[(String, String)],
    ) -> Result<TraceResult> {
        // Prepare CStrings before fork so the child does zero heap allocation after fork!
        let c_prog = CString::new(command[0].as_str())?;
        let c_args: Vec<CString> = command
            .iter()
            .map(|a| CString::new(a.as_str()))
            .collect::<std::result::Result<_, _>>()?;
        let mut c_argv: Vec<*const libc::c_char> = c_args.iter().map(|s| s.as_ptr()).collect();
        c_argv.push(std::ptr::null());
        let c_env_owned: Vec<CString> = if extra_env.is_empty() {
            Vec::new()
        } else {
            use std::os::unix::ffi::OsStrExt;
            let overrides: BTreeSet<&str> = extra_env.iter().map(|(k, _)| k.as_str()).collect();
            let mut entries = Vec::new();
            for (k, v) in std::env::vars_os() {
                if k.to_str().is_some_and(|ks| overrides.contains(ks) || ks == "LAYR_PROJECT" || ks == "LAYR_LINE") {
                    continue;
                }
                let mut raw = Vec::with_capacity(k.len() + 1 + v.len());
                raw.extend_from_slice(k.as_bytes());
                raw.push(b'=');
                raw.extend_from_slice(v.as_bytes());
                if let Ok(cs) = CString::new(raw) {
                    entries.push(cs);
                }
            }
            for (k, v) in extra_env {
                entries.push(CString::new(format!("{k}={v}"))?);
            }
            entries
        };
        let mut c_envp: Vec<*const libc::c_char> = c_env_owned.iter().map(|s| s.as_ptr()).collect();
        if !c_envp.is_empty() {
            c_envp.push(std::ptr::null());
        }
        let c_cwd = CString::new(workspace.to_string_lossy().as_bytes())?;
        let bpf = build_seccomp_bpf();

        // Create pipes for stdout and stderr.
        let mut out_pipe = [0i32; 2];
        let mut err_pipe = [0i32; 2];
        if unsafe { libc::pipe(out_pipe.as_mut_ptr()) } != 0 {
            bail!("pipe(stdout) failed");
        }
        if unsafe { libc::pipe(err_pipe.as_mut_ptr()) } != 0 {
            unsafe {
                libc::close(out_pipe[0]);
                libc::close(out_pipe[1]);
            }
            bail!("pipe(stderr) failed");
        }

        let pid = unsafe { libc::fork() };
        if pid < 0 {
            bail!("fork failed: {}", std::io::Error::last_os_error());
        }

        if pid == 0 {
            // Child process: redirect stdout/stderr, chdir, TRACEME, install seccomp filter, execvp.
            unsafe {
                libc::close(out_pipe[0]);
                libc::close(err_pipe[0]);
                libc::dup2(out_pipe[1], libc::STDOUT_FILENO);
                libc::dup2(err_pipe[1], libc::STDERR_FILENO);
                libc::close(out_pipe[1]);
                libc::close(err_pipe[1]);

                if libc::chdir(c_cwd.as_ptr()) != 0 {
                    libc::_exit(126);
                }
                if libc::syscall(libc::SYS_ptrace, PTRACE_TRACEME, 0, 0, 0) != 0 {
                    libc::_exit(125);
                }
                // Stop so parent can attach PTRACE_O_TRACESECCOMP before we install the filter!
                libc::raise(libc::SIGSTOP);

                if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
                    libc::_exit(124);
                }
                let fprog = SockFprog {
                    len: bpf.len() as u16,
                    filter: bpf.as_ptr(),
                };
                if libc::prctl(
                    libc::PR_SET_SECCOMP,
                    libc::SECCOMP_MODE_FILTER,
                    &fprog as *const SockFprog,
                    0,
                    0,
                ) != 0
                {
                    libc::_exit(123);
                }
                if c_envp.is_empty() {
                    libc::execvp(c_prog.as_ptr(), c_argv.as_ptr());
                } else {
                    libc::execvpe(c_prog.as_ptr(), c_argv.as_ptr(), c_envp.as_ptr());
                }
                libc::_exit(127);
            }
        }

        // Parent tracer: close write ends and drain stdout/stderr on background threads so pipes never block!
        unsafe {
            libc::close(out_pipe[1]);
            libc::close(err_pipe[1]);
        }
        let out_handle = std::thread::spawn(move || {
            let mut f = unsafe { fs::File::from_raw_fd(out_pipe[0]) };
            let mut buf = Vec::new();
            let _ = f.read_to_end(&mut buf);
            String::from_utf8_lossy(&buf).to_string()
        });
        let err_handle = std::thread::spawn(move || {
            let mut f = unsafe { fs::File::from_raw_fd(err_pipe[0]) };
            let mut buf = Vec::new();
            let _ = f.read_to_end(&mut buf);
            String::from_utf8_lossy(&buf).to_string()
        });

        // Wait for initial SIGSTOP from root child.
        let mut status: libc::c_int = 0;
        if unsafe { libc::waitpid(pid, &mut status, 0) } < 0 {
            bail!("initial waitpid failed");
        }
        if !libc::WIFSTOPPED(status) {
            let _ = out_handle.join();
            let _ = err_handle.join();
            bail!("child exited before ptrace attach (status={status})");
        }

        let opts =
            PTRACE_O_TRACEFORK | PTRACE_O_TRACEVFORK | PTRACE_O_TRACECLONE | PTRACE_O_TRACEEXEC | PTRACE_O_TRACESECCOMP;
        if unsafe { libc::syscall(libc::SYS_ptrace, PTRACE_SETOPTIONS, pid, 0, opts) } != 0 {
            let err = std::io::Error::last_os_error();
            unsafe { libc::kill(pid, libc::SIGKILL) };
            let _ = out_handle.join();
            let _ = err_handle.join();
            bail!("PTRACE_SETOPTIONS failed: {err}");
        }
        unsafe {
            libc::syscall(libc::SYS_ptrace, PTRACE_CONT, pid, 0, 0);
        }

        let mut seen_pids: HashSet<libc::pid_t> = HashSet::new();
        seen_pids.insert(pid);
        let mut res = TraceResult {
            backend: "seccomp-ptrace".to_string(),
            ..Default::default()
        };
        let mut root_exit: Option<i32> = None;

        loop {
            let mut st: libc::c_int = 0;
            let wpid = unsafe { libc::waitpid(-1, &mut st, __WALL) };
            if wpid < 0 {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::ECHILD) {
                    break;
                }
                if err.raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                break;
            }
            if libc::WIFEXITED(st) {
                let code = libc::WEXITSTATUS(st);
                if wpid == pid {
                    root_exit = Some(code);
                }
                seen_pids.remove(&wpid);
                continue;
            }
            if libc::WIFSIGNALED(st) {
                let sig = libc::WTERMSIG(st);
                if wpid == pid {
                    root_exit = Some(128 + sig);
                }
                seen_pids.remove(&wpid);
                continue;
            }
            if libc::WIFSTOPPED(st) {
                let sig = libc::WSTOPSIG(st);
                let event = (st >> 16) as i32;
                let mut deliver_sig: libc::c_long = 0;

                if sig == libc::SIGTRAP && event == PTRACE_EVENT_SECCOMP {
                    inspect_seccomp_syscall(wpid, workspace, exclude_prefixes, &mut res);
                } else if sig == libc::SIGTRAP {
                    // Fork/vfork/clone/exec event or post-execve synthetic SIGTRAP — suppress.
                } else if sig == libc::SIGSTOP && seen_pids.insert(wpid) {
                    // Initial stop of newly cloned child/thread — suppress.
                } else {
                    deliver_sig = sig as libc::c_long;
                }

                unsafe {
                    libc::syscall(libc::SYS_ptrace, PTRACE_CONT, wpid, 0, deliver_sig);
                }
            }
        }

        res.stdout = out_handle.join().unwrap_or_default();
        res.stderr = err_handle.join().unwrap_or_default();
        res.exit_code = root_exit.unwrap_or(-1);
        if res.exit_code == 123 || res.exit_code == 124 || res.exit_code == 125 {
            bail!("child seccomp/ptrace setup failed (code {})", res.exit_code);
        }
        Ok(res)
    }

    fn inspect_seccomp_syscall(
        pid: libc::pid_t,
        workspace: &Path,
        excludes: &[String],
        res: &mut TraceResult,
    ) {
        let mut regs = UserRegs::default();
        let mut iov = libc::iovec {
            iov_base: (&mut regs as *mut UserRegs).cast(),
            iov_len: std::mem::size_of::<UserRegs>(),
        };
        if unsafe {
            libc::syscall(
                libc::SYS_ptrace,
                PTRACE_GETREGSET,
                pid,
                NT_PRSTATUS,
                &mut iov as *mut libc::iovec,
            )
        } != 0
        {
            return;
        }

        let Some((dirfd, path_ptr, is_write)) = extract_syscall_path_args(&regs) else {
            return;
        };
        if path_ptr == 0 {
            return;
        }
        let Some(raw_path) = read_tracee_cstr(pid, path_ptr) else {
            return;
        };
        if raw_path.is_empty() {
            return;
        }

        let abs_path = if raw_path.starts_with('/') {
            PathBuf::from(&raw_path)
        } else {
            let base = if dirfd == libc::AT_FDCWD {
                fs::read_link(format!("/proc/{pid}/cwd")).ok()
            } else {
                fs::read_link(format!("/proc/{pid}/fd/{dirfd}")).ok()
            };
            let Some(base_dir) = base else {
                return;
            };
            base_dir.join(&raw_path)
        };

        let Some(rel) = workspace_rel(workspace, &abs_path, excludes) else {
            return;
        };

        if is_write {
            res.written_paths.insert(rel);
            return;
        }
        if res.written_paths.contains(&rel) {
            return;
        }

        match fs::symlink_metadata(&abs_path) {
            Ok(meta) => {
                if meta.is_dir() && !meta.file_type().is_symlink() {
                    res.dir_paths.insert(rel);
                } else {
                    res.read_paths.insert(rel);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if !rel.is_empty() {
                    res.negative_paths.insert(rel);
                }
            }
            Err(_) => {}
        }
    }

    #[cfg(target_arch = "aarch64")]
    fn extract_syscall_path_args(regs: &UserRegs) -> Option<(i32, u64, bool)> {
        let nr = regs.regs[8] as u32;
        let write_mask = (libc::O_WRONLY | libc::O_RDWR | libc::O_CREAT | libc::O_TRUNC) as u64;
        match nr {
            56 => Some((regs.regs[0] as i32, regs.regs[1], (regs.regs[2] & write_mask) != 0)), // openat
            437 => Some((regs.regs[0] as i32, regs.regs[1], false)), // openat2 (conservatively track; flags in struct)
            79 | 78 | 48 | 439 | 291 => Some((regs.regs[0] as i32, regs.regs[1], false)), // newfstatat/readlinkat/faccessat/faccessat2/statx
            221 => Some((libc::AT_FDCWD, regs.regs[0], false)), // execve
            _ => None,
        }
    }

    #[cfg(target_arch = "x86_64")]
    fn extract_syscall_path_args(regs: &UserRegs) -> Option<(i32, u64, bool)> {
        let nr = regs.orig_rax as u32;
        let write_mask = (libc::O_WRONLY | libc::O_RDWR | libc::O_CREAT | libc::O_TRUNC) as u64;
        match nr {
            2 => Some((libc::AT_FDCWD, regs.rdi, (regs.rsi & write_mask) != 0)), // open
            4 | 6 | 21 | 59 | 89 => Some((libc::AT_FDCWD, regs.rdi, false)),    // stat/lstat/access/execve/readlink
            257 => Some((regs.rdi as i32, regs.rsi, (regs.rdx & write_mask) != 0)), // openat
            262 | 267 | 269 | 332 | 437 | 439 => Some((regs.rdi as i32, regs.rsi, false)),
            _ => None,
        }
    }

    fn read_tracee_cstr(pid: libc::pid_t, addr: u64) -> Option<String> {
        let mut buf = [0u8; 4096];
        // Read up to page boundary first so we never fault on an unmapped next page!
        let page_rem = 4096 - ((addr as usize) & 4095);
        let first_len = page_rem.min(buf.len());
        let local_iov = libc::iovec {
            iov_base: buf.as_mut_ptr().cast(),
            iov_len: first_len,
        };
        let remote_iov = libc::iovec {
            iov_base: addr as *mut libc::c_void,
            iov_len: first_len,
        };
        let n = unsafe {
            libc::syscall(
                libc::SYS_process_vm_readv,
                pid,
                &local_iov as *const libc::iovec,
                1usize,
                &remote_iov as *const libc::iovec,
                1usize,
                0usize,
            )
        };
        if n <= 0 {
            return None;
        }
        let slice = &buf[..(n as usize)];
        let nul = slice.iter().position(|&b| b == 0).unwrap_or(slice.len());
        Some(String::from_utf8_lossy(&slice[..nul]).to_string())
    }
}
