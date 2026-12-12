//! Cryptographic `Peer` identity registry and Ed25519 request authentication (ADR-0008).
//!
//! Pure Ed25519 + X25519 identity — zero host OS UID/SID coupling anywhere.

use anyhow::{anyhow, bail, Result};
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use ed25519_dalek::VerifyingKey;
use layr_core::{
    now_unix, verify_peer_signature, GlobalConfig, LocalPeerConfig, PeerRecord, ProjectDb, Repo,
};
use layr_objects::{wrap_layer_key, LayerKey};
use rusqlite::params;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

pub const HEADER_PEER: &str = "x-layr-peer";
pub const HEADER_SIG: &str = "x-layr-sig";
pub const HEADER_TS: &str = "x-layr-ts";

/// Maximum accepted clock skew between peers for signed HTTP requests (seconds).
pub const MAX_CLOCK_SKEW_SECS: i64 = 300;

/// Derive the canonical 24-hex-char Peer ID from a base64 Ed25519 public key.
/// Matches `LocalPeerConfig::generate` in `layr-core`.
pub fn derive_peer_id(pub_sign_b64: &str) -> Result<String> {
    let raw = B64
        .decode(pub_sign_b64.trim())
        .map_err(|e| anyhow!("invalid peer Ed25519 public key base64: {e}"))?;
    let arr: [u8; 32] = raw
        .try_into()
        .map_err(|_| anyhow!("invalid peer Ed25519 public key length (expected 32 bytes)"))?;
    // Validate that the bytes represent a valid Ed25519 point.
    let _vk = VerifyingKey::from_bytes(&arr)
        .map_err(|e| anyhow!("invalid Ed25519 verifying key: {e}"))?;
    Ok(hex::encode(&blake3::hash(&arr).as_bytes()[..12]))
}

/// Decode and validate a 32-byte X25519 public key from base64.
pub fn decode_box_public(pub_box_b64: &str) -> Result<[u8; 32]> {
    let raw = B64
        .decode(pub_box_b64.trim())
        .map_err(|e| anyhow!("invalid peer X25519 public key base64: {e}"))?;
    raw.try_into()
        .map_err(|_| anyhow!("invalid peer X25519 public key length (expected 32 bytes)"))
}

/// Validate a `PeerRecord`'s cryptographic fields (`peer_id` matches `pub_sign`, valid `pub_box`).
pub fn validate_peer_record(peer: &PeerRecord) -> Result<()> {
    let derived = derive_peer_id(&peer.pub_sign)?;
    if peer.peer_id != derived {
        bail!(
            "peer_id '{}' does not match Ed25519 public key (expected '{derived}')",
            peer.peer_id
        );
    }
    let _ = decode_box_public(&peer.pub_box)?;
    Ok(())
}

/// Upsert a `PeerRecord` into a project's `meta.sqlite` `peers` table.
/// Preserves and merges existing capabilities if the peer already exists.
pub fn register_peer(db: &ProjectDb, peer: &PeerRecord) -> Result<()> {
    validate_peer_record(peer)?;
    let existing = get_peer(db, &peer.peer_id)?;
    let mut caps: BTreeSet<String> = existing
        .map(|p| p.caps.into_iter().collect())
        .unwrap_or_default();
    for c in &peer.caps {
        if !c.trim().is_empty() {
            caps.insert(c.trim().to_string());
        }
    }
    let merged_caps: Vec<String> = caps.into_iter().collect();
    let caps_json = serde_json::to_string(&merged_caps)?;
    let added_at = if peer.added_at > 0 { peer.added_at } else { now_unix() };

    db.write(|tx| {
        tx.execute(
            "INSERT INTO peers(peer_id, name, pub_sign, pub_box, caps_json, added_at)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(peer_id) DO UPDATE SET
               name = excluded.name,
               pub_sign = excluded.pub_sign,
               pub_box = excluded.pub_box,
               caps_json = excluded.caps_json",
            params![
                peer.peer_id,
                peer.name,
                peer.pub_sign,
                peer.pub_box,
                caps_json,
                added_at,
            ],
        )?;
        Ok(())
    })
}

/// List all registered peers in `meta.sqlite`, ordered by `added_at` then `name`.
pub fn list_peers(db: &ProjectDb) -> Result<Vec<PeerRecord>> {
    db.read(|conn| {
        let mut stmt = conn.prepare(
            "SELECT peer_id, name, pub_sign, pub_box, caps_json, added_at
             FROM peers ORDER BY added_at ASC, name ASC",
        )?;
        let rows = stmt.query_map([], |r| {
            let caps_s: String = r.get(4)?;
            Ok(PeerRecord {
                peer_id: r.get(0)?,
                name: r.get(1)?,
                pub_sign: r.get(2)?,
                pub_box: r.get(3)?,
                caps: serde_json::from_str(&caps_s).unwrap_or_default(),
                added_at: r.get(5)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    })
}

/// Fetch a single `PeerRecord` by `peer_id` from `meta.sqlite`.
pub fn get_peer(db: &ProjectDb, peer_id: &str) -> Result<Option<PeerRecord>> {
    db.read(|conn| {
        let mut stmt = conn.prepare(
            "SELECT peer_id, name, pub_sign, pub_box, caps_json, added_at
             FROM peers WHERE peer_id = ?1",
        )?;
        let mut rows = stmt.query(params![peer_id])?;
        if let Some(r) = rows.next()? {
            let caps_s: String = r.get(4)?;
            Ok(Some(PeerRecord {
                peer_id: r.get(0)?,
                name: r.get(1)?,
                pub_sign: r.get(2)?,
                pub_box: r.get(3)?,
                caps: serde_json::from_str(&caps_s).unwrap_or_default(),
                added_at: r.get(5)?,
            }))
        } else {
            Ok(None)
        }
    })
}

/// Remove a peer from `meta.sqlite`. Returns `true` if a row was deleted.
pub fn remove_peer(db: &ProjectDb, peer_id: &str) -> Result<bool> {
    let n = db.write(|tx| {
        let changed = tx.execute("DELETE FROM peers WHERE peer_id = ?1", params![peer_id])?;
        Ok(changed)
    })?;
    Ok(n > 0)
}

fn for_each_project_db(home: &Path, mut f: impl FnMut(&str, ProjectDb) -> Result<()>) -> Result<()> {
    for proj in Repo::list_projects(home)? {
        let db_path = home.join("projects").join(&proj).join("meta.sqlite");
        if db_path.is_file() {
            f(&proj, ProjectDb::open_existing(db_path)?)?;
        }
    }
    Ok(())
}

fn update_peer_caps_in_db(db: &ProjectDb, peer_id: &str, caps: &[String]) -> Result<()> {
    let caps_json = serde_json::to_string(caps)?;
    db.write(|tx| {
        tx.execute("UPDATE peers SET caps_json = ?1 WHERE peer_id = ?2", params![caps_json, peer_id])?;
        Ok(())
    })
}

/// Remove a peer from the `peers` table completely. Returns `true` if a row was deleted.
/// When called on the home-wide `peers.sqlite`, also removes the peer from all project DBs.
pub fn revoke_peer(db: &ProjectDb, peer_id: &str) -> Result<bool> {
    let mut removed = remove_peer(db, peer_id)?;
    if db.path().file_name() == Some(OsStr::new("peers.sqlite"))
        && let Some(home) = db.path().parent()
    {
        for_each_project_db(home, |_, pdb| {
            if remove_peer(&pdb, peer_id)? { removed = true; }
            Ok(())
        })?;
    }
    Ok(removed)
}

/// Add declarative capabilities (`read`, `write`, `admin`, `run`, `layer:<name>`) to a peer.
pub fn grant_caps(db: &ProjectDb, peer_id: &str, caps: &[String]) -> Result<PeerRecord> {
    let mut peer = get_peer(db, peer_id)?
        .ok_or_else(|| anyhow!("peer '{peer_id}' not found in registry"))?;
    let add: Vec<&str> = caps.iter().map(|s| s.trim()).filter(|s| !s.is_empty()).collect();
    let mut set: BTreeSet<String> = peer.caps.into_iter().collect();
    for c in &add { set.insert((*c).to_string()); }
    peer.caps = set.into_iter().collect();
    update_peer_caps_in_db(db, peer_id, &peer.caps)?;
    if db.path().file_name() == Some(OsStr::new("peers.sqlite"))
        && let Some(home) = db.path().parent()
    {
        for_each_project_db(home, |_, pdb| {
            if let Some(mut proj_peer) = get_peer(&pdb, peer_id)? {
                let mut pset: BTreeSet<String> = proj_peer.caps.into_iter().collect();
                for c in &add { pset.insert((*c).to_string()); }
                proj_peer.caps = pset.into_iter().collect();
                update_peer_caps_in_db(&pdb, peer_id, &proj_peer.caps)?;
            }
            Ok(())
        })?;
    }
    Ok(peer)
}

/// Revoke capabilities from a peer. Returns the peer's remaining capabilities.
/// Fails if the peer is not found in `db`. When called on `peers.sqlite`, propagates to all projects.
pub fn revoke_caps(db: &ProjectDb, peer_id: &str, caps_to_remove: &[String]) -> Result<Vec<String>> {
    let mut peer = get_peer(db, peer_id)?
        .ok_or_else(|| anyhow!("peer '{peer_id}' not found in registry"))?;
    let revoke: BTreeSet<&str> = caps_to_remove.iter().map(|s| s.trim()).filter(|s| !s.is_empty()).collect();
    let should_remove = |c: &str| {
        revoke.contains(c)
            || c.strip_prefix("layer:").and_then(|rest| rest.rsplit_once('/')).is_some_and(|(_, lname)| revoke.contains(format!("layer:{lname}").as_str()))
    };
    peer.caps.retain(|c| !should_remove(c));
    update_peer_caps_in_db(db, peer_id, &peer.caps)?;
    if db.path().file_name() == Some(OsStr::new("peers.sqlite"))
        && let Some(home) = db.path().parent()
    {
        for_each_project_db(home, |_, pdb| {
            if let Some(mut proj_peer) = get_peer(&pdb, peer_id)? {
                proj_peer.caps.retain(|c| !should_remove(c));
                update_peer_caps_in_db(&pdb, peer_id, &proj_peer.caps)?;
            }
            Ok(())
        })?;
    }
    Ok(peer.caps)
}

/// Result of rotating a private layer's symmetric 32-byte encryption key.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LayerKeyRotationReport {
    pub layer: String,
    pub old_key_id: String,
    pub new_key_id: String,
    pub history_path: PathBuf,
    pub archived_key_count: usize,
    /// Peer IDs in `<home>/peers.sqlite` that still hold `layer:<layer>` and received
    /// a wrapped copy of the new key.
    pub authorized_peers: Vec<String>,
    /// Peer IDs that previously held a wrapped key for `<layer>` and no longer have access.
    pub revoked_peers: Vec<String>,
}

/// Load authoritative trusted peers: `<home>/peers.sqlite` is the sole authority whenever it
/// exists (preventing stale project DB backups from resurrecting revoked peers); falls back to
/// `repo.db` only when no home registry exists.
pub fn load_merged_peers(repo: &Repo) -> std::collections::BTreeMap<String, PeerRecord> {
    let mut map = std::collections::BTreeMap::new();
    if repo.home.join("peers.sqlite").is_file() {
        if let Ok(hdb) = open_home_peers_db(&repo.home) && let Ok(ps) = list_peers(&hdb) {
            for p in ps { map.insert(p.peer_id.clone(), p); }
        }
        return map;
    }
    if let Ok(ps) = list_peers(&repo.db) {
        for p in ps { map.insert(p.peer_id.clone(), p); }
    }
    map
}

/// Rotate the active 32-byte symmetric key for an encrypted layer.
///
/// Wraps the new key strictly for the local peer plus registered peers holding effective
/// authorization (`has_layer_cap`). Any prior wrapped-key holder lacking authorization is
/// excluded and listed in `revoked_peers`.
pub fn rotate_private_layer_key(repo: &Repo, layer_name: &str) -> Result<LayerKeyRotationReport> {
    let layer_name = layer_name.trim();
    if layer_name.is_empty() || layer_name == "main" || layer_name.contains('/') || layer_name.contains('\\') || layer_name.contains("..") {
        bail!("invalid private layer name '{layer_name}'");
    }
    let layers = repo.list_layers()?;
    let layer_rec = layers.iter().find(|l| l.name == layer_name)
        .ok_or_else(|| anyhow!("private layer '{layer_name}' not found"))?;
    if !layer_rec.visibility.is_encrypted() { bail!("layer '{layer_name}' is not an encrypted layer"); }
    let current_keys = repo.layer_keys()?;
    let old_key = current_keys.get(layer_name)
        .ok_or_else(|| anyhow!("local peer does not hold active key for private layer '{layer_name}'"))?;
    let (old_key_id, new_key) = (old_key.key_id(), LayerKey::generate());
    let new_key_id = new_key.key_id();
    let next_epoch = layer_rec.wrapped_keys.iter()
        .filter(|w| w.signer_peer_id.is_some() && w.signature_b64.is_some())
        .map(|w| w.key_epoch).max().unwrap_or(0).saturating_add(1);
    let (local_peer_id, my_box_pub) = (repo.global_cfg.peer.id.clone(), repo.global_cfg.peer.box_public_bytes()?);
    let sign_wk = |mut wk: layr_objects::WrappedLayerKey| -> Result<layr_objects::WrappedLayerKey> {
        wk.key_epoch = next_epoch;
        repo.sign_layer_wrap(&mut wk, layer_name, &new_key_id, &layer_rec.paths)?;
        Ok(wk)
    };
    let mut new_wrapped_keys = vec![sign_wk(wrap_layer_key(&new_key, layer_name, &local_peer_id, &my_box_pub)?)?];
    let mut authorized_set: BTreeSet<String> = BTreeSet::new();
    for peer in load_merged_peers(repo).into_values() {
        if peer.peer_id != local_peer_id && has_layer_cap_for_project(&peer, &repo.project, layer_name) {
            let peer_box_pub = decode_box_public(&peer.pub_box)?;
            new_wrapped_keys.push(sign_wk(wrap_layer_key(&new_key, layer_name, &peer.peer_id, &peer_box_pub)?)?);
            authorized_set.insert(peer.peer_id);
        }
    }
    let revoked_peers: Vec<String> = layer_rec.wrapped_keys.iter()
        .filter(|wk| wk.peer_id != local_peer_id && !authorized_set.contains(&wk.peer_id))
        .map(|wk| wk.peer_id.clone()).collect::<BTreeSet<_>>().into_iter().collect();
    let (history_path, archived_key_count) = repo.archive_layer_key(layer_name, old_key)?;
    let wrapped_json = serde_json::to_string(&new_wrapped_keys)?;
    repo.db.write(|tx| {
        tx.execute("UPDATE layers SET key_id = ?1, wrapped_keys_json = ?2 WHERE name = ?3", params![new_key_id, wrapped_json, layer_name])?;
        Ok(())
    })?;
    Ok(LayerKeyRotationReport {
        layer: layer_name.to_string(), old_key_id, new_key_id, history_path, archived_key_count,
        authorized_peers: authorized_set.into_iter().collect(), revoked_peers,
    })
}

/// Check whether `peer` possesses capability `required` (with `"admin"` implying all caps).
pub fn has_cap(peer: &PeerRecord, required: &str) -> bool {
    peer.caps.iter().any(|c| c == "admin" || c == required)
}

/// Check whether `peer` is authorized to access `layer_name`.
/// Public layer `"main"` requires `"read"` (or `"write"`/`"admin"`); private layers require
/// `"layer:<name>"` (or `"layer:*"` or `"admin"`).
pub fn has_layer_cap(peer: &PeerRecord, layer_name: &str) -> bool {
    if layer_name == layr_core::MAIN_LAYER { return true; }
    let explicit = format!("layer:{layer_name}");
    peer.caps.iter().any(|c| c == "admin" || c == "layer:*" || c == &explicit)
}

pub fn has_layer_cap_for_project(peer: &PeerRecord, project: &str, layer_name: &str) -> bool {
    has_layer_cap(peer, layer_name) || peer.caps.iter().any(|c| c == &format!("layer:{project}/{layer_name}"))
}

/// Open the home-wide peer registry (`~/.layr/peers.sqlite`) used alongside per-project
/// `meta.sqlite` databases so global object pool endpoints can authenticate peers across projects.
pub fn open_home_peers_db(home: &Path) -> Result<ProjectDb> {
    ProjectDb::open(home.join("peers.sqlite"))
}

/// Register a peer in the home-wide registry AND optionally in a specific project (or all projects).
pub fn register_peer_in_home(
    home: &Path,
    project_opt: Option<&str>,
    peer: &PeerRecord,
) -> Result<()> {
    let home_db = open_home_peers_db(home)?;
    register_peer(&home_db, peer)?;

    match project_opt {
        Some(project) => {
            let db_path = home.join("projects").join(project).join("meta.sqlite");
            if db_path.is_file() {
                let pdb = ProjectDb::open(&db_path)?;
                register_peer(&pdb, peer)?;
            }
        }
        None => {
            let _ = for_each_project_db(home, |_, pdb| { let _ = register_peer(&pdb, peer); Ok(()) });
        }
    }
    Ok(())
}

/// Resolve an authenticating `PeerRecord` within `home`:
/// 1. Local machine's own `GlobalConfig.peer` (always full admin on itself)
/// 2. Target project's `meta.sqlite` (when `project_opt` is provided)
/// 3. Home-wide `peers.sqlite`
/// 4. Any existing project's `meta.sqlite` (merging caps if found in multiple places)
pub fn find_peer_in_home(home: &Path, project_opt: Option<&str>, peer_id: &str) -> Result<Option<PeerRecord>> {
    if let Ok(cfg) = GlobalConfig::load_or_init(home) && cfg.peer.id == peer_id {
        return Ok(Some(PeerRecord {
            peer_id: cfg.peer.id, name: cfg.peer.name, pub_sign: cfg.peer.sign_public_b64, pub_box: cfg.peer.box_public_b64,
            caps: vec!["read".into(), "write".into(), "admin".into(), "run".into()], added_at: 0,
        }));
    }
    let home_db_path = home.join("peers.sqlite");
    if home_db_path.is_file() {
        return get_peer(&ProjectDb::open(&home_db_path)?, peer_id);
    }
    fn merge(found: &mut Option<PeerRecord>, rec: PeerRecord) {
        match found {
            None => *found = Some(rec),
            Some(ex) => {
                let mut set: BTreeSet<String> = ex.caps.iter().cloned().collect();
                set.extend(rec.caps);
                ex.caps = set.into_iter().collect();
            }
        }
    }
    let mut found: Option<PeerRecord> = None;
    if let Some(proj) = project_opt {
        let db_path = home.join("projects").join(proj).join("meta.sqlite");
        if db_path.is_file() && let Ok(pdb) = ProjectDb::open_existing(&db_path) && let Ok(Some(p)) = get_peer(&pdb, peer_id) { merge(&mut found, p); }
    }
    if found.is_none() {
        for proj in Repo::list_projects(home).unwrap_or_default() {
            let db_path = home.join("projects").join(&proj).join("meta.sqlite");
            if db_path.is_file() && let Ok(pdb) = ProjectDb::open_existing(&db_path) && let Ok(Some(p)) = get_peer(&pdb, peer_id) { merge(&mut found, p); }
        }
    }
    Ok(found)
}

/// Ed25519 request authentication headers attached to every peer HTTP request.
#[derive(Clone, Debug)]
pub struct RequestAuthHeaders {
    pub peer_id: String,
    pub ts: String,
    pub sig: String,
}

/// Canonical domain-separated signing payload covering method, path+query, timestamp, and body hash.
pub fn canonical_request_payload(
    method: &str,
    path_and_query: &str,
    ts: &str,
    body: &[u8],
) -> Vec<u8> {
    let body_hash = blake3::hash(body).to_hex();
    format!(
        "layr:v2:req\n{}\n{}\n{}\n{}",
        method.to_ascii_uppercase(),
        path_and_query,
        ts.trim(),
        body_hash
    )
    .into_bytes()
}

/// Sign an outgoing HTTP request with the local peer's Ed25519 key.
pub fn sign_request(
    local_peer: &LocalPeerConfig,
    method: &str,
    path_and_query: &str,
    body: &[u8],
) -> Result<RequestAuthHeaders> {
    let ts = now_unix().to_string();
    let msg = canonical_request_payload(method, path_and_query, &ts, body);
    let sig = local_peer.sign_bytes(&msg)?;
    Ok(RequestAuthHeaders {
        peer_id: local_peer.id.clone(),
        ts,
        sig,
    })
}

/// Verify an incoming HTTP request's Ed25519 signature (`X-Layr-Peer`, `X-Layr-Ts`, `X-Layr-Sig`)
/// against a registered `PeerRecord`, checking both timestamp freshness and cryptographic validity.
pub fn verify_request_sig(
    peer: &PeerRecord,
    method: &str,
    path_and_query: &str,
    ts_str: &str,
    body: &[u8],
    sig_b64: &str,
) -> Result<()> {
    let ts: i64 = ts_str
        .trim()
        .parse()
        .map_err(|_| anyhow!("invalid X-Layr-Ts timestamp header"))?;
    let skew = (now_unix() - ts).abs();
    if skew > MAX_CLOCK_SKEW_SECS {
        bail!("request timestamp expired or skewed by {skew}s (max {MAX_CLOCK_SKEW_SECS}s)");
    }
    let msg = canonical_request_payload(method, path_and_query, ts_str.trim(), body);
    let ok = verify_peer_signature(&peer.pub_sign, &msg, sig_b64.trim())?;
    if !ok {
        bail!("invalid Ed25519 signature for peer '{}'", peer.peer_id);
    }
    Ok(())
}
