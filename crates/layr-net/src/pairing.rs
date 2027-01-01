//! One-command LAN peer pairing (ADR-0008).
//!
//! Host A runs `PeerServer` with a short single-use pairing code and optional `--layer <name>`
//! grants. Host B calls `pair_with_peer` which exchanges Ed25519 + X25519 keys over
//! `POST /v2/pair`, receives X25519-wrapped private layer keys, configures `~/.layr/config.toml`
//! with `priority = 10`, `caches = Auto`, and stores unlocked layer metadata in `meta.sqlite`.

use crate::{
    http_client::MeteredHttpClient,
    peer::{decode_box_public, derive_peer_id, register_peer_in_home},
    protocol::block_on_net,
    remote::{cloud_base_url, peer_base_url},
    util::project_db_path,
};
use anyhow::{Context, Result, bail, ensure};
use layr_core::{CacheSyncPolicy, GlobalConfig, LayerVisibility, PeerRecord, RemotePolicyConfig, Repo, now_unix};
use layr_objects::{WrappedLayerKey, unwrap_layer_key};
use rand::{TryRng, rngs::SysRng};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeSet, path::Path, sync::Mutex};

const CROCKFORD: &[u8] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

/// Default pairing code lifetime (10 minutes).
pub const DEFAULT_PAIR_TTL_SECS: u64 = 600;

/// Map a named pairing role (`"reader"`, `"contributor"`, `"admin"`) to its base capabilities.
pub fn caps_for_role(role: &str) -> Result<Vec<String>> {
    let caps: &[&str] = match role.trim().to_ascii_lowercase().as_str() {
        "reader" => &["read"],
        "contributor" => &["read", "write"],
        "admin" => &["read", "write", "run"],
        other => bail!("unknown pairing role '{other}' (expected 'reader', 'contributor', or 'admin')"),
    };
    Ok(caps.iter().map(|s| (*s).to_string()).collect())
}

/// Generate a human-friendly 8-character single-use Crockford Base32 code (`XXXX-XXXX`).
pub fn generate_pair_code() -> String {
    let mut rnd = [0u8; 8];
    SysRng.try_fill_bytes(&mut rnd).expect("OS CSPRNG");
    let mut chars = Vec::with_capacity(9);
    for (i, &b) in rnd.iter().enumerate() {
        if i == 4 {
            chars.push(b'-');
        }
        chars.push(CROCKFORD[b as usize % CROCKFORD.len()]);
    }
    String::from_utf8(chars).expect("ASCII Crockford code")
}

fn normalize_code(code: &str) -> String {
    code.chars().filter(|c| !c.is_whitespace() && *c != '-').map(|c| c.to_ascii_uppercase()).collect()
}

pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let diff = a.len() ^ b.len();
    let max = a.len().max(b.len());
    let mut acc = diff;
    for i in 0..max {
        acc |= usize::from(a.get(i).copied().unwrap_or(0) ^ b.get(i).copied().unwrap_or(0));
    }
    std::hint::black_box(acc) == 0
}

#[derive(Debug)]
struct PairStateInner {
    normalized_code: String,
    display_code: String,
    expires_at: i64,
    consumed_by: Option<(String, String, String)>,
    completed_response: Option<PairResponse>,
    granted_layers: Vec<String>,
    granted_caps: Vec<String>,
    project: Option<String>,
}

/// Server-side atomic single-use pairing state held by `PeerServer`.
#[derive(Debug)]
pub struct PeerPairState {
    inner: Mutex<PairStateInner>,
}

#[derive(Clone, Debug)]
pub struct ConsumedPairGrant {
    pub granted_layers: Vec<String>,
    pub granted_caps: Vec<String>,
    pub project: Option<String>,
}

impl PeerPairState {
    /// Create a fresh single-use pairing state with an automatically generated 8-char code
    /// and default full capabilities (`read`, `write`, `run`).
    pub fn generate(ttl_secs: u64, granted_layers: Vec<String>, project: Option<String>) -> Self {
        Self::generate_with_caps(ttl_secs, vec!["read".into(), "write".into(), "run".into()], granted_layers, project)
    }

    /// Create a fresh single-use pairing state with explicit base capabilities (`base_caps`)
    /// and an optional list of private `layers` to unlock.
    pub fn generate_with_caps(ttl_secs: u64, base_caps: Vec<String>, layers: Vec<String>, project: Option<String>) -> Self {
        let code = generate_pair_code();
        Self::with_code_and_caps(code, ttl_secs, base_caps, layers, project)
    }

    /// Create a single-use pairing state with a caller-specified code, explicit `base_caps`,
    /// and optional private `granted_layers`.
    pub fn with_code_and_caps(
        code: impl Into<String>,
        ttl_secs: u64,
        base_caps: Vec<String>,
        granted_layers: Vec<String>,
        project: Option<String>,
    ) -> Self {
        let display_code = code.into();
        let normalized_code = normalize_code(&display_code);
        let mut caps: BTreeSet<_> =
            base_caps.into_iter().map(|c| c.trim().to_string()).filter(|c| !c.is_empty() && !c.starts_with("layer:")).collect();
        let clean_layers: Vec<_> = granted_layers
            .into_iter()
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty() && l != "main" && l != "*")
            .collect();
        for l in &clean_layers {
            caps.insert(match project.as_deref() {
                Some(p) if !p.is_empty() => format!("layer:{p}/{l}"),
                _ => format!("layer:{l}"),
            });
        }
        let expires_at = now_unix().saturating_add(ttl_secs as i64);
        Self {
            inner: Mutex::new(PairStateInner {
                normalized_code,
                display_code,
                expires_at,
                consumed_by: None,
                completed_response: None,
                granted_layers: clean_layers,
                granted_caps: caps.into_iter().collect(),
                project,
            }),
        }
    }

    /// Human-readable pairing code to display on host A.
    pub fn code(&self) -> String {
        self.inner.lock().expect("pair state poisoned").display_code.clone()
    }

    /// Returns `true` if this single-use code has already been consumed.
    #[cfg(test)]
    pub fn is_consumed(&self) -> bool {
        self.inner.lock().expect("pair state poisoned").consumed_by.is_some()
    }

    /// Atomically verify and consume the single-use pairing code.
    /// Allows idempotent retry by the same peer (matching peer_id + signing + box keys) until TTL.
    pub fn try_consume(
        &self,
        submitted_code: &str,
        peer_id: &str,
        pub_sign: &str,
        pub_box: &str,
    ) -> Result<(ConsumedPairGrant, Option<PairResponse>)> {
        let mut guard = self.inner.lock().expect("pair state poisoned");
        ensure!(now_unix() <= guard.expires_at, "pairing code has expired");
        let submitted = normalize_code(submitted_code);
        ensure!(
            !submitted.is_empty() && constant_time_eq(submitted.as_bytes(), guard.normalized_code.as_bytes()),
            "invalid pairing code"
        );
        let caller = (peer_id.to_string(), pub_sign.to_string(), pub_box.to_string());
        ensure!(guard.consumed_by.as_ref().is_none_or(|prev| prev == &caller), "pairing code has already been used");
        guard.consumed_by = Some(caller);
        Ok((
            ConsumedPairGrant {
                granted_layers: guard.granted_layers.clone(),
                granted_caps: guard.granted_caps.clone(),
                project: guard.project.clone(),
            },
            guard.completed_response.clone(),
        ))
    }

    pub fn record_completed(&self, resp: PairResponse) {
        self.inner.lock().expect("pair state poisoned").completed_response = Some(resp);
    }
}

/// JSON request payload for `POST /v2/pair`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PairRequest {
    pub code: String,
    pub peer_id: String,
    pub name: String,
    pub pub_sign: String,
    pub pub_box: String,
    #[serde(default)]
    pub project: Option<String>,
    #[serde(default)]
    pub requested_layers: Vec<String>,
}

fn default_private_visibility() -> LayerVisibility {
    LayerVisibility::Private
}

/// An encrypted (`private` or `asset`) layer key wrapped for the joining peer during pairing.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PairGrantedLayer {
    pub project: String,
    pub layer_name: String,
    #[serde(default = "default_private_visibility")]
    pub visibility: LayerVisibility,
    pub key_id: Option<String>,
    pub paths: Vec<String>,
    pub wrapped_key: WrappedLayerKey,
}

/// JSON response payload for `POST /v2/pair`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PairResponse {
    pub peer_id: String,
    pub name: String,
    pub pub_sign: String,
    pub pub_box: String,
    pub granted_caps: Vec<String>,
    #[serde(default)]
    pub granted_layers: Vec<PairGrantedLayer>,
}

/// Result returned by `pair_with_peer` on the joining workstation.
#[derive(Clone, Debug)]
pub struct PairOutcome {
    pub remote_name: String,
    pub remote_policy: RemotePolicyConfig,
    pub server_peer: PeerRecord,
    pub unlocked_layers: Vec<String>,
}

/// Server-side handler for `POST /v2/pair`.
pub fn handle_pair_request(home: &Path, pair_state: &PeerPairState, req: PairRequest) -> Result<PairResponse> {
    // 1. Validate joining peer's cryptographic identity BEFORE consuming the code.
    let expected_id = derive_peer_id(&req.pub_sign)?;
    if req.peer_id != expected_id {
        bail!("joining peer_id '{}' does not match Ed25519 public key (expected '{expected_id}')", req.peer_id);
    }
    let peer_box_pub = decode_box_public(&req.pub_box)?;

    // 2. Atomically verify and consume the single-use code (idempotent for same peer keys until TTL).
    let (grant, cached_resp) = pair_state.try_consume(&req.code, &req.peer_id, &req.pub_sign, &req.pub_box)?;
    if let Some(resp) = cached_resp {
        if crate::peer::find_peer_in_home(home, None, &req.peer_id)?.is_none() {
            bail!("peer '{}' has been revoked", req.peer_id);
        }
        return Ok(resp);
    }

    // 3. Target projects on server + effective private layers and scoped capabilities.
    let target_projects = if let Some(p) = grant.project.as_deref() {
        vec![p.to_string()]
    } else if let Some(p) = req.project.as_deref()
        && project_db_path(home, p).is_file()
    {
        vec![p.to_string()]
    } else {
        Repo::list_projects(home).unwrap_or_default()
    };
    let scoped_proj = grant.project.is_some() || req.project.is_some();
    let requested_private: BTreeSet<_> =
        req.requested_layers.iter().map(|s| s.trim().to_string()).filter(|s| !s.is_empty() && s != "main").collect();
    let effective_layers: Vec<_> = if requested_private.is_empty() {
        grant.granted_layers.clone()
    } else {
        grant.granted_layers.iter().filter(|l| requested_private.contains(*l)).cloned().collect()
    };
    let mut caps: BTreeSet<_> = grant.granted_caps.iter().filter(|c| !c.starts_with("layer:")).cloned().collect();
    for l in &effective_layers {
        if scoped_proj {
            for p in &target_projects {
                caps.insert(format!("layer:{p}/{l}"));
            }
        } else {
            caps.insert(format!("layer:{l}"));
        }
    }
    let granted_caps: Vec<_> = caps.into_iter().collect();

    let joining_peer = PeerRecord {
        peer_id: req.peer_id.clone(),
        name: if req.name.trim().is_empty() { req.peer_id.clone() } else { req.name.trim().to_string() },
        pub_sign: req.pub_sign.clone(),
        pub_box: req.pub_box.clone(),
        caps: granted_caps.clone(),
        added_at: now_unix(),
    };

    register_peer_in_home(home, None, &joining_peer)?;
    for proj in &target_projects {
        let _ = register_peer_in_home(home, Some(proj), &joining_peer);
    }

    // 5. Wrap any granted private layer keys for the joining peer via X25519 `wrap_layer_key`.
    let mut granted_layers_out = vec![];
    for proj in &target_projects {
        let Ok(repo) = Repo::open(home, proj) else {
            continue;
        };
        for layer_name in &effective_layers {
            if !repo.list_layers()?.iter().any(|l| l.name == *layer_name && l.visibility.is_encrypted()) {
                continue;
            }
            if repo.grant_layer_to_peer(layer_name, &req.peer_id, &peer_box_pub).is_ok()
                && let Some(updated) = repo.list_layers()?.into_iter().find(|l| l.name == *layer_name)
                && let Some(wk) = updated.wrapped_keys.into_iter().find(|w| w.peer_id == req.peer_id)
            {
                granted_layers_out.push(PairGrantedLayer {
                    project: proj.clone(),
                    layer_name: layer_name.clone(),
                    visibility: updated.visibility,
                    key_id: updated.key_id,
                    paths: updated.paths,
                    wrapped_key: wk,
                });
            }
        }
    }

    let server_cfg = GlobalConfig::load_or_init(home)?;
    let resp = PairResponse {
        peer_id: server_cfg.peer.id,
        name: server_cfg.peer.name,
        pub_sign: server_cfg.peer.sign_public_b64,
        pub_box: server_cfg.peer.box_public_b64,
        granted_caps,
        granted_layers: granted_layers_out,
    };
    pair_state.record_completed(resp.clone());
    Ok(resp)
}

/// Normalize a peer address (`127.0.0.1:9000`, `peer://...`, `http://...`, `layr://...`)
/// into `(http_base_url, config_remote_url)`.
pub(crate) fn normalize_pair_addr(addr: &str) -> (String, String) {
    let trimmed = addr.trim().trim_end_matches('/');
    if let Some(rest) = trimmed.strip_prefix("peer://") {
        (peer_base_url(rest), format!("peer://{}", rest.trim_start_matches("http://")))
    } else if let Some(rest) = trimmed.strip_prefix("layr://") {
        (cloud_base_url(rest), format!("layr://{rest}"))
    } else if let Some(rest) = trimmed.strip_prefix("http://") {
        (trimmed.to_string(), format!("peer://{rest}"))
    } else if trimmed.starts_with("https://") {
        (trimmed.to_string(), trimmed.to_string())
    } else {
        (format!("http://{trimmed}"), format!("peer://{trimmed}"))
    }
}

/// Client helper for 1-command LAN pairing (`layr peer join <addr> <code> [--layer private]`).
///
/// Executes `POST /v2/pair`, saves the peer remote into `~/.layr/config.toml` with
/// `priority = 10`, `caches = Auto`, `layers = ["main", ...]`, and unwraps/stores any granted
/// private layer keys into the local project's `meta.sqlite`.
pub fn pair_with_peer(
    home: impl AsRef<Path>,
    project_opt: Option<&str>,
    addr: &str,
    code: &str,
    requested_layers: Vec<String>,
) -> Result<PairOutcome> {
    let (home, project) = (home.as_ref().to_path_buf(), project_opt.map(str::to_string));
    let (addr, code) = (addr.to_string(), code.to_string());
    block_on_net(async move { pair_with_peer_async(&home, project.as_deref(), &addr, &code, requested_layers).await })
}

/// Async version of `pair_with_peer` for async callers and tests.
pub async fn pair_with_peer_async(
    home: &Path,
    project_opt: Option<&str>,
    addr: &str,
    code: &str,
    requested_layers: Vec<String>,
) -> Result<PairOutcome> {
    let mut cfg = GlobalConfig::load_or_init(home)?;
    let (http_base, remote_url) = normalize_pair_addr(addr);
    let url = format!("{http_base}/v2/pair");

    let req_body = PairRequest {
        code: code.to_string(),
        peer_id: cfg.peer.id.clone(),
        name: cfg.peer.name.clone(),
        pub_sign: cfg.peer.sign_public_b64.clone(),
        pub_box: cfg.peer.box_public_b64.clone(),
        project: project_opt.map(str::to_string),
        requested_layers: requested_layers.clone(),
    };

    let client = MeteredHttpClient::default_client()?;
    let body = serde_json::to_vec(&req_body)?;
    let resp = client
        .send(layr_objects::cost::net_op::peer::PAIR, http::Method::POST, &url, &[("content-type", "application/json")], body)
        .await
        .with_context(|| format!("POST {url}"))?;
    let status = resp.status();
    if !status.is_success() {
        let text = resp.text_bounded(64 * 1024).await.unwrap_or_default();
        bail!("pairing with {addr} failed ({status}): {}", text.trim());
    }
    let pair_resp: PairResponse =
        serde_json::from_slice(&resp.bytes_bounded(crate::wire::MAX_PAIR_BODY_BYTES).await?).context("decode PairResponse")?;

    // Cryptographically verify the server's peer_id matches its Ed25519 public key.
    let expected_server_id = derive_peer_id(&pair_resp.pub_sign)?;
    if pair_resp.peer_id != expected_server_id {
        bail!("server peer_id '{}' does not match its Ed25519 public key", pair_resp.peer_id);
    }
    let _ = decode_box_public(&pair_resp.pub_box)?;

    // Verify & unwrap all granted private layer keys and store them into local meta.sqlite.
    let my_box_sec = cfg.peer.box_secret_bytes()?;
    let mut layers_allowed: BTreeSet<_> = ["main".to_string()].into_iter().collect();
    let mut unlocked_layers = vec![];

    for gl in &pair_resp.granted_layers {
        layr_core::layer::validate_non_main_layer_name(&gl.layer_name)?;
        if !requested_layers.is_empty() && !requested_layers.contains(&gl.layer_name) {
            bail!("server granted unrequested layer '{}'", gl.layer_name);
        }
        // Cryptographically verify we can actually unwrap the key and match declared key_id!
        let unwrapped = unwrap_layer_key(&gl.wrapped_key, &gl.layer_name, &my_box_sec)
            .with_context(|| format!("unwrap granted private layer '{}'", gl.layer_name))?;
        if let Some(ref kid) = gl.key_id
            && unwrapped.key_id() != *kid
        {
            bail!("granted layer '{}' key_id '{kid}' does not match unwrapped key", gl.layer_name);
        }

        let target_proj = project_opt.unwrap_or(&gl.project);
        if !target_proj.is_empty() {
            if project_opt.is_none() {
                Repo::validate_open_project_name(target_proj)?;
            }
            let exists = project_db_path(home, target_proj).is_file();
            let repo = if exists { Repo::open(home, target_proj)? } else { Repo::init(home, target_proj)? };
            upsert_wrapped_layer(&repo, gl)?;
        }
        layers_allowed.insert(gl.layer_name.clone());
        if !unlocked_layers.contains(&gl.layer_name) {
            unlocked_layers.push(gl.layer_name.clone());
        }
    }

    // Also include any valid layer:<name> or layer:<proj>/<name> capabilities returned by server.
    for cap in &pair_resp.granted_caps {
        if let Some(rest) = cap.strip_prefix("layer:") {
            let lname = match rest.split_once('/') {
                Some((proj, l)) if project_opt.is_none_or(|p| p == proj) => l,
                Some(_) => continue,
                None => rest,
            };
            if lname == layr_core::MAIN_LAYER || layr_core::layer::validate_non_main_layer_name(lname).is_ok() {
                layers_allowed.insert(lname.to_string());
            }
        }
    }

    // Save the remote into `~/.layr/config.toml` with symmetric LAN defaults.
    let remote_name = sanitize_remote_name(&pair_resp.name, &pair_resp.peer_id);
    let remote_layers: Vec<_> = layers_allowed.into_iter().collect();
    let remote_policy = RemotePolicyConfig {
        url: remote_url,
        priority: 10,
        caches: CacheSyncPolicy::Auto,
        layers: remote_layers.clone(),
        peer_id: Some(pair_resp.peer_id.clone()),
        ..Default::default()
    };
    cfg.remotes.insert(remote_name.clone(), remote_policy.clone());
    cfg.save(home)?;

    // Register server peer locally with bounded sync capabilities (never trust server-chosen admin/run/wildcard caps).
    let mut local_caps = vec!["read".to_string(), "write".to_string()];
    for l in &remote_layers {
        local_caps.push(match project_opt {
            Some(p) if l != layr_core::MAIN_LAYER => format!("layer:{p}/{l}"),
            _ => format!("layer:{l}"),
        });
    }
    let server_peer = PeerRecord {
        peer_id: pair_resp.peer_id.clone(),
        name: pair_resp.name.clone(),
        pub_sign: pair_resp.pub_sign.clone(),
        pub_box: pair_resp.pub_box.clone(),
        caps: local_caps,
        added_at: now_unix(),
    };
    register_peer_in_home(home, project_opt, &server_peer)?;
    for gl in &pair_resp.granted_layers {
        let tp = project_opt.unwrap_or(&gl.project);
        if !tp.is_empty() && project_opt != Some(tp) {
            let _ = register_peer_in_home(home, Some(tp), &server_peer);
        }
    }

    Ok(PairOutcome { remote_name, remote_policy, server_peer, unlocked_layers })
}

fn upsert_wrapped_layer(repo: &Repo, gl: &PairGrantedLayer) -> Result<()> {
    let vis = if gl.visibility.is_encrypted() { gl.visibility.clone() } else { layr_core::LayerVisibility::Private };
    let rec = layr_core::LayerRecord {
        name: gl.layer_name.clone(),
        visibility: vis,
        key_id: gl.key_id.clone(),
        wrapped_keys: vec![gl.wrapped_key.clone()],
        paths: gl.paths.clone(),
        remote_url: None,
        created_at: now_unix(),
    };
    let existing = repo.list_layers()?;
    if !rec.paths.is_empty() {
        let mut candidate = existing.clone();
        let mut changed = false;
        if let Some(ex) = candidate.iter_mut().find(|l| l.name == rec.name) {
            if ex.paths.is_empty() {
                ex.paths = rec.paths.clone();
                changed = true;
            }
        } else {
            candidate.push(rec.clone());
            changed = true;
        }
        if changed {
            repo.verify_layer_routing_preserved(&existing, &candidate)?;
        }
    }
    let allow_key_update = existing.iter().find(|l| l.name == rec.name).is_none_or(|ex| ex.key_id.is_none());
    repo.db.write(|tx| Repo::merge_wire_layer_tx(tx, &rec, allow_key_update, false, false))
}

fn sanitize_remote_name(name: &str, fallback_id: &str) -> String {
    let clean: String =
        name.trim().chars().map(|c| if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') { c } else { '-' }).collect();
    if clean.is_empty() { format!("peer-{}", &fallback_id[..fallback_id.len().min(8)]) } else { clean }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pairing_code_allows_same_peer_retry_and_rejects_other_keys_or_revoked() {
        let state = PeerPairState::with_code_and_caps("ABCD-EFGH", 600, vec!["read".into()], vec!["sec".into()], None);
        assert!(!state.is_consumed());
        assert!(state.try_consume("WRONG-CODE", "p1", "s1", "b1").is_err());
        assert!(!state.is_consumed());
        state.try_consume("abcd efgh", "p1", "s1", "b1").unwrap();
        assert!(state.is_consumed());
        // Same peer keys can retry idempotently before TTL.
        state.try_consume("ABCD-EFGH", "p1", "s1", "b1").unwrap();
        // Any different peer_id or key is rejected.
        assert!(state.try_consume("ABCD-EFGH", "p2", "s1", "b1").is_err());
        assert!(state.try_consume("ABCD-EFGH", "p1", "s2", "b1").is_err());
        assert!(state.try_consume("ABCD-EFGH", "p1", "s1", "b2").is_err());

        // End-to-end handler: completed pairing caches response and refuses replay after revocation.
        let home_a = std::env::temp_dir().join(format!("layr-pair-revoke-a-{}-{}", std::process::id(), rand::random::<u32>()));
        let home_b = std::env::temp_dir().join(format!("layr-pair-revoke-b-{}-{}", std::process::id(), rand::random::<u32>()));
        let _ = (std::fs::remove_dir_all(&home_a), std::fs::remove_dir_all(&home_b));
        let _ = GlobalConfig::load_or_init(&home_a).unwrap();
        let cfg_b = GlobalConfig::load_or_init(&home_b).unwrap();
        let ps = PeerPairState::with_code_and_caps("WXYZ-2345", 600, vec!["read".into()], vec![], None);
        let req = PairRequest {
            code: "WXYZ-2345".into(),
            peer_id: cfg_b.peer.id.clone(),
            name: "b".into(),
            pub_sign: cfg_b.peer.sign_public_b64.clone(),
            pub_box: cfg_b.peer.box_public_b64.clone(),
            project: None,
            requested_layers: vec![],
        };
        let r1 = handle_pair_request(&home_a, &ps, req.clone()).unwrap();
        let r2 = handle_pair_request(&home_a, &ps, req.clone()).unwrap();
        assert_eq!(r1.peer_id, r2.peer_id);
        // Revoke peer B -> retry must be refused and peer must stay absent.
        let db = crate::peer::open_home_peers_db(&home_a).unwrap();
        crate::peer::remove_peer(&db, &cfg_b.peer.id).unwrap();
        assert!(handle_pair_request(&home_a, &ps, req).is_err(), "revoked peer must not re-pair with same code");
        assert!(crate::peer::find_peer_in_home(&home_a, None, &cfg_b.peer.id).unwrap().is_none());
        let _ = (std::fs::remove_dir_all(&home_a), std::fs::remove_dir_all(&home_b));
    }

    #[tokio::test]
    async fn pairing_bounds_server_caps_and_prevents_key_overwrite() {
        let home_srv = std::env::temp_dir().join(format!("layr-pair-cap-srv-{}", rand::random::<u64>()));
        let home_cli = std::env::temp_dir().join(format!("layr-pair-cap-cli-{}", rand::random::<u64>()));
        let _ = (std::fs::remove_dir_all(&home_srv), std::fs::remove_dir_all(&home_cli));
        let _ = GlobalConfig::load_or_init(&home_srv).unwrap();
        let _ = GlobalConfig::load_or_init(&home_cli).unwrap();
        let repo_srv = Repo::init(&home_srv, "demo").unwrap();
        repo_srv.create_private_layer("sec", vec!["sec/**".into()]).unwrap();

        let ps = std::sync::Arc::new(PeerPairState::with_code_and_caps(
            "CAP1-CAP2",
            600,
            vec!["read".into(), "write".into(), "admin".into(), "run".into(), "layer:*".into()],
            vec!["sec".into()],
            Some("demo".into()),
        ));
        let srv = crate::PeerServer::bind(&home_srv, "127.0.0.1:0", Some(ps), None).await.unwrap();
        let out = pair_with_peer_async(&home_cli, Some("demo"), &srv.http_url(), "CAP1-CAP2", vec!["sec".into()]).await.unwrap();
        for forbidden in ["admin", "run", "layer:*", "layer:sec"] {
            assert!(!out.server_peer.caps.iter().any(|c| c == forbidden), "must not grant cap '{forbidden}'");
        }
        assert!(out.server_peer.caps.iter().any(|c| c == "layer:demo/sec"));
        assert!(crate::peer::has_layer_cap_for_project(&out.server_peer, "demo", "sec"));
        assert!(!crate::peer::has_layer_cap_for_project(&out.server_peer, "prod", "sec"));
        // Server-side project-scoped pairing (without admin/layer:*) must scope layer cap to demo/sec.
        let scoped_cli = layr_core::LocalPeerConfig::generate("scoped-cli");
        let scoped_ps = PeerPairState::with_code_and_caps(
            "SCOP-1234",
            600,
            vec!["read".into(), "write".into()],
            vec!["sec".into()],
            Some("demo".into()),
        );
        let scoped_req = PairRequest {
            code: "SCOP-1234".into(),
            peer_id: scoped_cli.id.clone(),
            name: "scoped-cli".into(),
            pub_sign: scoped_cli.sign_public_b64.clone(),
            pub_box: scoped_cli.box_public_b64.clone(),
            project: Some("demo".into()),
            requested_layers: vec!["sec".into()],
        };
        let scoped_resp = handle_pair_request(&home_srv, &scoped_ps, scoped_req).unwrap();
        assert!(scoped_resp.granted_caps.iter().any(|c| c == "layer:demo/sec"));
        assert!(!scoped_resp.granted_caps.iter().any(|c| c == "layer:sec"));
        let srv_side_peer = crate::peer::find_peer_in_home(&home_srv, Some("demo"), &scoped_cli.id).unwrap().unwrap();
        assert!(crate::peer::has_layer_cap_for_project(&srv_side_peer, "demo", "sec"));
        assert!(!crate::peer::has_layer_cap_for_project(&srv_side_peer, "prod", "sec"));
        // Without home peers.sqlite, find_peer_cached must fail closed for an unrelated project
        // and strip admin/layer:* when aggregating across projects for project_opt == None.
        let _ = std::fs::remove_file(home_srv.join("peers.sqlite"));
        let _ = Repo::init(&home_srv, "prod").unwrap();
        let priv_admin = PeerRecord {
            peer_id: scoped_cli.id.clone(),
            name: "scoped-cli".into(),
            pub_sign: scoped_cli.sign_public_b64.clone(),
            pub_box: scoped_cli.box_public_b64.clone(),
            caps: vec!["read".into(), "admin".into(), "layer:*".into(), "layer:demo/sec".into()],
            added_at: now_unix(),
        };
        crate::peer::register_peer_in_home(&home_srv, Some("demo"), &priv_admin).unwrap();
        let _ = std::fs::remove_file(home_srv.join("peers.sqlite"));
        assert!(
            crate::peer::find_peer_in_home(&home_srv, Some("prod"), &scoped_cli.id).unwrap().is_none(),
            "peer registered only in demo must not resolve for prod"
        );
        let merged = crate::peer::find_peer_in_home(&home_srv, None, &scoped_cli.id).unwrap().unwrap();
        assert!(!merged.caps.iter().any(|c| c == "admin" || c == "layer:*"), "merged caps must strip admin/layer:*");

        // Re-upserting an existing layer with a different key must NOT overwrite its established key_id.
        let repo_cli = Repo::open(&home_cli, "demo").unwrap();
        let orig_kid = repo_cli.get_layer("sec").unwrap().unwrap().key_id.clone().unwrap();
        let cfg_cli = GlobalConfig::load_or_init(&home_cli).unwrap();
        let rogue_key = layr_objects::LayerKey::generate();
        let pub_box = decode_box_public(&cfg_cli.peer.box_public_b64).unwrap();
        let rogue_wk = layr_objects::wrap_layer_key(&rogue_key, "sec", &cfg_cli.peer.id, &pub_box).unwrap();
        upsert_wrapped_layer(
            &repo_cli,
            &PairGrantedLayer {
                project: "demo".into(),
                layer_name: "sec".into(),
                visibility: layr_core::LayerVisibility::Private,
                key_id: Some(rogue_key.key_id()),
                paths: vec!["sec/**".into()],
                wrapped_key: rogue_wk,
            },
        )
        .unwrap();
        assert_eq!(repo_cli.get_layer("sec").unwrap().unwrap().key_id.as_deref(), Some(orig_kid.as_str()));
        let _ = (std::fs::remove_dir_all(&home_srv), std::fs::remove_dir_all(&home_cli));
    }
}
