//! Cryptographic `Peer` identity registry and Ed25519 request authentication (ADR-0008).
//!
//! Pure Ed25519 + X25519 identity — zero host OS UID/SID coupling anywhere.

use anyhow::{anyhow, bail, Result};
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use ed25519_dalek::VerifyingKey;
use layr_core::{
    now_unix, verify_peer_signature, GlobalConfig, LayerVisibility, LocalPeerConfig, PeerRecord,
    ProjectDb, Repo,
};
use layr_objects::{wrap_layer_key, LayerKey};
use rusqlite::params;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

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

/// Remove a peer from the `peers` table completely. Returns `true` if a row was deleted.
/// When called on the home-wide `peers.sqlite`, also removes the peer from all
/// `<home>/projects/*/meta.sqlite` registries so `PeerServer` immediately rejects it.
pub fn revoke_peer(db: &ProjectDb, peer_id: &str) -> Result<bool> {
    let mut removed = remove_peer(db, peer_id)?;
    if db.path().file_name() == Some(OsStr::new("peers.sqlite")) {
        if let Some(home) = db.path().parent() {
            for proj in Repo::list_projects(home).unwrap_or_default() {
                let proj_db_path = home.join("projects").join(&proj).join("meta.sqlite");
                if proj_db_path.is_file() {
                    if let Ok(pdb) = ProjectDb::open(&proj_db_path) {
                        if let Ok(true) = remove_peer(&pdb, peer_id) {
                            removed = true;
                        }
                    }
                }
            }
        }
    }
    Ok(removed)
}

/// Add declarative capabilities (`read`, `write`, `admin`, `run`, `layer:<name>`) to a peer.
pub fn grant_caps(db: &ProjectDb, peer_id: &str, caps: &[String]) -> Result<PeerRecord> {
    let mut peer = get_peer(db, peer_id)?
        .ok_or_else(|| anyhow!("peer '{peer_id}' not found in registry"))?;
    let mut set: BTreeSet<String> = peer.caps.into_iter().collect();
    for c in caps {
        if !c.trim().is_empty() {
            set.insert(c.trim().to_string());
        }
    }
    peer.caps = set.into_iter().collect();
    let caps_json = serde_json::to_string(&peer.caps)?;
    db.write(|tx| {
        tx.execute(
            "UPDATE peers SET caps_json = ?1 WHERE peer_id = ?2",
            params![caps_json, peer_id],
        )?;
        Ok(())
    })?;
    Ok(peer)
}

/// Revoke capabilities from a peer. Returns the peer's remaining capabilities.
/// Fails if the peer is not found in `db`.
/// When called on the home-wide `peers.sqlite`, also propagates the revocation
/// to matching peer rows in `<home>/projects/*/meta.sqlite`.
pub fn revoke_caps(
    db: &ProjectDb,
    peer_id: &str,
    caps_to_remove: &[String],
) -> Result<Vec<String>> {
    let mut peer = get_peer(db, peer_id)?
        .ok_or_else(|| anyhow!("peer '{peer_id}' not found in registry"))?;
    let revoke: BTreeSet<&str> = caps_to_remove
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();
    peer.caps.retain(|c| !revoke.contains(c.as_str()));
    let caps_json = serde_json::to_string(&peer.caps)?;
    db.write(|tx| {
        tx.execute(
            "UPDATE peers SET caps_json = ?1 WHERE peer_id = ?2",
            params![caps_json, peer_id],
        )?;
        Ok(())
    })?;

    if db.path().file_name() == Some(OsStr::new("peers.sqlite")) {
        if let Some(home) = db.path().parent() {
            for proj in Repo::list_projects(home).unwrap_or_default() {
                let proj_db_path = home.join("projects").join(&proj).join("meta.sqlite");
                if proj_db_path.is_file() {
                    if let Ok(pdb) = ProjectDb::open(&proj_db_path) {
                        if let Ok(Some(mut proj_peer)) = get_peer(&pdb, peer_id) {
                            proj_peer.caps.retain(|c| !revoke.contains(c.as_str()));
                            if let Ok(proj_caps_json) = serde_json::to_string(&proj_peer.caps) {
                                let _ = pdb.write(|tx| {
                                    tx.execute(
                                        "UPDATE peers SET caps_json = ?1 WHERE peer_id = ?2",
                                        params![proj_caps_json, peer_id],
                                    )?;
                                    Ok(())
                                });
                            }
                        }
                    }
                }
            }
        }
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

/// Rotate the active 32-byte symmetric key for a private layer.
///
/// 1. Verifies `layer_name` is a private layer and the local peer holds its current key.
/// 2. Archives the previous base64 key in append-only `<project>/keys/<layer>.history.json`.
/// 3. Generates a brand-new random 32-byte `LayerKey`, wraps it for the local peer plus all
///    remaining peers in `<home>/peers.sqlite` that still hold `layer:<layer_name>`, and
///    updates `layers.key_id` and `layers.wrapped_keys_json` in `repo.db`.
pub fn rotate_private_layer_key(
    repo: &Repo,
    layer_name: &str,
) -> Result<LayerKeyRotationReport> {
    let layer_name = layer_name.trim();
    if layer_name.is_empty()
        || layer_name == "main"
        || layer_name.contains('/')
        || layer_name.contains('\\')
        || layer_name.contains("..")
    {
        bail!("invalid private layer name '{layer_name}'");
    }

    let layers = repo.list_layers()?;
    let layer_rec = layers
        .iter()
        .find(|l| l.name == layer_name)
        .ok_or_else(|| anyhow!("private layer '{layer_name}' not found"))?;
    if layer_rec.visibility != LayerVisibility::Private {
        bail!("layer '{layer_name}' is not a private layer");
    }

    let current_keys = repo.layer_keys()?;
    let old_key = current_keys.get(layer_name).ok_or_else(|| {
        anyhow!("local peer does not hold active key for private layer '{layer_name}'")
    })?;
    let old_key_id = old_key.key_id();
    let old_key_b64 = old_key.to_base64();

    let new_key = LayerKey::generate();
    let new_key_id = new_key.key_id();
    let local_peer_id = repo.global_cfg.peer.id.clone();
    let my_box_pub = repo.global_cfg.peer.box_public_bytes()?;
    let mut new_wrapped_keys = vec![wrap_layer_key(
        &new_key,
        layer_name,
        &local_peer_id,
        &my_box_pub,
    )?];

    // Inspect `<home>/peers.sqlite` for remaining peers that still hold `layer:<layer_name>`.
    let mut authorized_set: BTreeSet<String> = BTreeSet::new();
    let home_peers_path = repo.home.join("peers.sqlite");
    if home_peers_path.is_file() {
        let home_db = open_home_peers_db(&repo.home)?;
        for peer in list_peers(&home_db)? {
            if peer.peer_id == local_peer_id {
                continue;
            }
            if has_layer_cap(&peer, layer_name) {
                let peer_box_pub = decode_box_public(&peer.pub_box)?;
                new_wrapped_keys.push(wrap_layer_key(
                    &new_key,
                    layer_name,
                    &peer.peer_id,
                    &peer_box_pub,
                )?);
                authorized_set.insert(peer.peer_id);
            }
        }
    }

    // Any peer that previously held a wrapped key and is no longer authorized lost access.
    let mut revoked_set: BTreeSet<String> = BTreeSet::new();
    for wk in &layer_rec.wrapped_keys {
        if wk.peer_id != local_peer_id && !authorized_set.contains(&wk.peer_id) {
            revoked_set.insert(wk.peer_id.clone());
        }
    }

    // Archive the previous key under `<project>/keys/<layer>.history.json` (append-only)
    // BEFORE overwriting the active key in `meta.sqlite`.
    let keys_dir = repo.project_dir.join("keys");
    fs::create_dir_all(&keys_dir)?;
    #[cfg(unix)]
    {
        let _ = fs::set_permissions(&keys_dir, fs::Permissions::from_mode(0o700));
    }
    let history_path = keys_dir.join(format!("{layer_name}.history.json"));
    let mut history: Vec<String> = if history_path.is_file() {
        let raw = fs::read_to_string(&history_path)?;
        serde_json::from_str(&raw).map_err(|e| {
            anyhow!(
                "corrupt key history file '{}': {e}",
                history_path.display()
            )
        })?
    } else {
        Vec::new()
    };
    history.push(old_key_b64);
    let history_bytes = serde_json::to_vec_pretty(&history)?;
    let tmp_path = keys_dir.join(format!(
        ".{layer_name}.history.tmp.{}.{}",
        std::process::id(),
        rand::random::<u32>()
    ));
    fs::write(&tmp_path, &history_bytes)?;
    #[cfg(unix)]
    {
        let _ = fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o600));
    }
    fs::rename(&tmp_path, &history_path)?;

    // Persist the rotated key into the active layer keystore (`layers` table in `meta.sqlite`).
    let wrapped_json = serde_json::to_string(&new_wrapped_keys)?;
    repo.db.write(|tx| {
        tx.execute(
            "UPDATE layers SET key_id = ?1, wrapped_keys_json = ?2 WHERE name = ?3",
            params![new_key_id, wrapped_json, layer_name],
        )?;
        Ok(())
    })?;

    Ok(LayerKeyRotationReport {
        layer: layer_name.to_string(),
        old_key_id,
        new_key_id,
        history_path,
        archived_key_count: history.len(),
        authorized_peers: authorized_set.into_iter().collect(),
        revoked_peers: revoked_set.into_iter().collect(),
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
    if layer_name == "main" {
        return true;
    }
    let explicit = format!("layer:{layer_name}");
    peer.caps
        .iter()
        .any(|c| c == "admin" || c == "layer:*" || c == &explicit)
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
            for proj in Repo::list_projects(home).unwrap_or_default() {
                let db_path = home.join("projects").join(&proj).join("meta.sqlite");
                if db_path.is_file() {
                    let pdb = ProjectDb::open(&db_path)?;
                    let _ = register_peer(&pdb, peer);
                }
            }
        }
    }
    Ok(())
}

/// Resolve an authenticating `PeerRecord` within `home`:
/// 1. Local machine's own `GlobalConfig.peer` (always full admin on itself)
/// 2. Target project's `meta.sqlite` (when `project_opt` is provided)
/// 3. Home-wide `peers.sqlite`
/// 4. Any existing project's `meta.sqlite` (merging caps if found in multiple places)
pub fn find_peer_in_home(
    home: &Path,
    project_opt: Option<&str>,
    peer_id: &str,
) -> Result<Option<PeerRecord>> {
    if let Ok(cfg) = GlobalConfig::load_or_init(home) {
        if cfg.peer.id == peer_id {
            return Ok(Some(PeerRecord {
                peer_id: cfg.peer.id,
                name: cfg.peer.name,
                pub_sign: cfg.peer.sign_public_b64,
                pub_box: cfg.peer.box_public_b64,
                caps: vec![
                    "read".to_string(),
                    "write".to_string(),
                    "admin".to_string(),
                    "run".to_string(),
                ],
                added_at: 0,
            }));
        }
    }

    fn merge_peer(found: &mut Option<PeerRecord>, rec: PeerRecord) {
        match found {
            None => *found = Some(rec),
            Some(existing) => {
                let mut set: BTreeSet<String> = existing.caps.iter().cloned().collect();
                for c in rec.caps {
                    set.insert(c);
                }
                existing.caps = set.into_iter().collect();
            }
        }
    }

    let mut found: Option<PeerRecord> = None;

    if let Some(proj) = project_opt {
        let db_path = home.join("projects").join(proj).join("meta.sqlite");
        if db_path.is_file() {
            if let Ok(pdb) = ProjectDb::open(&db_path) {
                if let Ok(Some(p)) = get_peer(&pdb, peer_id) {
                    merge_peer(&mut found, p);
                }
            }
        }
    }

    let home_db_path = home.join("peers.sqlite");
    if home_db_path.is_file() {
        if let Ok(hdb) = ProjectDb::open(&home_db_path) {
            if let Ok(Some(p)) = get_peer(&hdb, peer_id) {
                merge_peer(&mut found, p);
            }
        }
    }

    // If still not found (e.g. peer was registered directly in a project DB and is hitting
    // a global `/v2/objects/*` endpoint), scan existing project DBs.
    if found.is_none() {
        for proj in Repo::list_projects(home).unwrap_or_default() {
            let db_path = home.join("projects").join(&proj).join("meta.sqlite");
            if db_path.is_file() {
                if let Ok(pdb) = ProjectDb::open(&db_path) {
                    if let Ok(Some(p)) = get_peer(&pdb, peer_id) {
                        merge_peer(&mut found, p);
                    }
                }
            }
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
