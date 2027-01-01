//! Cryptographic `Peer` identity registry and Ed25519 request authentication (ADR-0008).
//!
//! Pure Ed25519 + X25519 identity — zero host OS UID/SID coupling anywhere.

use crate::util::project_db_path;
use anyhow::{Result, anyhow, bail};
use ed25519_dalek::VerifyingKey;
use layr_core::{GlobalConfig, LocalPeerConfig, PeerRecord, ProjectDb, Repo, now_unix, verify_peer_signature};
use layr_objects::{LayerKey, decode_b64_array, fsutil::unpoison, wrap_layer_key};
use rusqlite::params;
use serde::{Deserialize, Serialize};
use serde_json::to_string;
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsStr,
    path::{Path, PathBuf},
    sync::Mutex,
};

pub const HEADER_PEER: &str = "x-layr-peer";
pub const HEADER_SIG: &str = "x-layr-sig";
pub const HEADER_TS: &str = "x-layr-ts";

/// Maximum accepted clock skew between peers for signed HTTP requests (seconds).
pub const MAX_CLOCK_SKEW_SECS: i64 = 300;

/// Derive the canonical 24-hex-char Peer ID from a base64 Ed25519 public key.
/// Matches `LocalPeerConfig::generate` in `layr-core`.
pub fn derive_peer_id(pub_sign_b64: &str) -> Result<String> {
    let arr = decode_b64_array::<32>(pub_sign_b64.trim(), "peer Ed25519 public key")?;
    // Validate that the bytes represent a valid Ed25519 point.
    let _vk = VerifyingKey::from_bytes(&arr).map_err(|e| anyhow!("invalid Ed25519 verifying key: {e}"))?;
    Ok(hex::encode(&blake3::hash(&arr).as_bytes()[..12]))
}

/// Decode and validate a 32-byte X25519 public key from base64.
pub fn decode_box_public(pub_box_b64: &str) -> Result<[u8; 32]> {
    decode_b64_array(pub_box_b64.trim(), "peer X25519 public key")
}

/// Validate a `PeerRecord`'s cryptographic fields (`peer_id` matches `pub_sign`, valid `pub_box`).
pub fn validate_peer_record(peer: &PeerRecord) -> Result<()> {
    let derived = derive_peer_id(&peer.pub_sign)?;
    if peer.peer_id != derived {
        bail!("peer_id '{}' does not match Ed25519 public key (expected '{derived}')", peer.peer_id);
    }
    let _ = decode_box_public(&peer.pub_box)?;
    Ok(())
}

/// Upsert a `PeerRecord` into a project's `meta.sqlite` `peers` table.
/// Preserves and merges existing capabilities if the peer already exists.
pub fn register_peer(db: &ProjectDb, peer: &PeerRecord) -> Result<()> {
    validate_peer_record(peer)?;
    let existing = get_peer(db, &peer.peer_id)?;
    let mut caps: BTreeSet<_> = existing.map_or_default(|p| p.caps.into_iter().collect());
    for c in &peer.caps {
        if !c.trim().is_empty() {
            caps.insert(c.trim().to_string());
        }
    }
    let merged_caps: Vec<_> = caps.into_iter().collect();
    let caps_json = to_string(&merged_caps)?;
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
            params![peer.peer_id, peer.name, peer.pub_sign, peer.pub_box, caps_json, added_at,],
        )?;
        Ok(())
    })
}

fn peer_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<PeerRecord> {
    let caps_s: String = r.get(4)?;
    Ok(PeerRecord {
        peer_id: r.get(0)?,
        name: r.get(1)?,
        pub_sign: r.get(2)?,
        pub_box: r.get(3)?,
        caps: serde_json::from_str(&caps_s).unwrap_or_default(),
        added_at: r.get(5)?,
    })
}

/// List all registered peers in `meta.sqlite`, ordered by `added_at` then `name`.
pub fn list_peers(db: &ProjectDb) -> Result<Vec<PeerRecord>> {
    db.query_vec(
        "SELECT peer_id, name, pub_sign, pub_box, caps_json, added_at
         FROM peers ORDER BY added_at ASC, name ASC",
        [],
        peer_from_row,
    )
}

/// Fetch a single `PeerRecord` by `peer_id` from `meta.sqlite`.
pub fn get_peer(db: &ProjectDb, peer_id: &str) -> Result<Option<PeerRecord>> {
    db.read(|conn| {
        let mut stmt = conn.prepare(
            "SELECT peer_id, name, pub_sign, pub_box, caps_json, added_at
             FROM peers WHERE peer_id = ?1",
        )?;
        let mut rows = stmt.query(params![peer_id])?;
        Ok(rows.next()?.map(peer_from_row).transpose()?)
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

fn for_each_project_db(home: &Path, mut f: impl FnMut(ProjectDb) -> Result<()>) -> Result<()> {
    for proj in Repo::list_projects(home)? {
        let db_path = project_db_path(home, &proj);
        if !db_path.is_file() {
            continue;
        }
        match ProjectDb::open_existing(&db_path) {
            Ok(db) => f(db)?,
            Err(e) if ProjectDb::is_legacy_schema_err(&e) => {
                eprintln!("warning: peer update skipped legacy project '{proj}': {e:#}");
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn propagate_if_home_peers_db(db: &ProjectDb, f: impl FnMut(ProjectDb) -> Result<()>) -> Result<()> {
    if db.path().file_name() == Some(OsStr::new("peers.sqlite"))
        && let Some(home) = db.path().parent()
    {
        for_each_project_db(home, f)?;
    }
    Ok(())
}

fn update_peer_caps_in_db(db: &ProjectDb, peer_id: &str, caps: &[String]) -> Result<()> {
    let caps_json = to_string(caps)?;
    db.write(|tx| {
        tx.execute("UPDATE peers SET caps_json = ?1 WHERE peer_id = ?2", params![caps_json, peer_id])?;
        Ok(())
    })
}

/// Remove a peer from the `peers` table completely. Returns `true` if a row was deleted.
/// When called on the home-wide `peers.sqlite`, also removes the peer from all project DBs.
pub fn revoke_peer(db: &ProjectDb, peer_id: &str) -> Result<bool> {
    let mut removed = remove_peer(db, peer_id)?;
    propagate_if_home_peers_db(db, |pdb| {
        if remove_peer(&pdb, peer_id)? {
            removed = true;
        }
        Ok(())
    })?;
    Ok(removed)
}

fn mutate_peer_caps(db: &ProjectDb, peer_id: &str, mut transform: impl FnMut(&mut Vec<String>)) -> Result<PeerRecord> {
    let mut peer = get_peer(db, peer_id)?.ok_or_else(|| anyhow!("peer '{peer_id}' not found in registry"))?;
    transform(&mut peer.caps);
    update_peer_caps_in_db(db, peer_id, &peer.caps)?;
    propagate_if_home_peers_db(db, |pdb| {
        if let Some(mut proj_peer) = get_peer(&pdb, peer_id)? {
            transform(&mut proj_peer.caps);
            update_peer_caps_in_db(&pdb, peer_id, &proj_peer.caps)?;
        }
        Ok(())
    })?;
    Ok(peer)
}

/// Add declarative capabilities (`read`, `write`, `admin`, `run`, `layer:<name>`) to a peer.
pub fn grant_caps(db: &ProjectDb, peer_id: &str, caps: &[String]) -> Result<PeerRecord> {
    let add: Vec<_> = caps.iter().map(|s| s.trim()).filter(|s| !s.is_empty()).collect();
    mutate_peer_caps(db, peer_id, |cur| {
        let mut set: BTreeSet<_> = std::mem::take(cur).into_iter().collect();
        for c in &add {
            set.insert((*c).to_string());
        }
        *cur = set.into_iter().collect();
    })
}

/// Revoke capabilities from a peer. Returns the peer's remaining capabilities.
/// Fails if the peer is not found in `db`. When called on `peers.sqlite`, propagates to all projects.
pub fn revoke_caps(db: &ProjectDb, peer_id: &str, caps_to_remove: &[String]) -> Result<Vec<String>> {
    let revoke: BTreeSet<_> = caps_to_remove.iter().map(|s| s.trim()).filter(|s| !s.is_empty()).collect();
    let should_remove = |c: &str| {
        revoke.contains(c)
            || c.strip_prefix("layer:")
                .and_then(|rest| rest.rsplit_once('/'))
                .is_some_and(|(_, lname)| revoke.contains(format!("layer:{lname}").as_str()))
    };
    Ok(mutate_peer_caps(db, peer_id, |cur| cur.retain(|c| !should_remove(c)))?.caps)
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
pub fn load_merged_peers(repo: &Repo) -> BTreeMap<String, PeerRecord> {
    let peers = if repo.home.join("peers.sqlite").is_file() {
        open_home_peers_db(&repo.home).and_then(|db| list_peers(&db))
    } else {
        list_peers(&repo.db)
    };
    peers.unwrap_or_default().into_iter().map(|p| (p.peer_id.clone(), p)).collect()
}

/// Rotate the active 32-byte symmetric key for an encrypted layer.
///
/// Wraps the new key strictly for the local peer plus registered peers holding effective
/// authorization (`has_layer_cap`). Any prior wrapped-key holder lacking authorization is
/// excluded and listed in `revoked_peers`.
pub fn rotate_private_layer_key(repo: &Repo, layer_name: &str) -> Result<LayerKeyRotationReport> {
    let layer_name = layer_name.trim();
    layr_core::layer::validate_non_main_layer_name(layer_name)?;
    let layers = repo.list_layers()?;
    let layer_rec =
        layers.iter().find(|l| l.name == layer_name).ok_or_else(|| anyhow!("private layer '{layer_name}' not found"))?;
    if !layer_rec.visibility.is_encrypted() {
        bail!("layer '{layer_name}' is not an encrypted layer");
    }
    let current_keys = repo.layer_keys()?;
    let old_key = current_keys
        .get(layer_name)
        .ok_or_else(|| anyhow!("local peer does not hold active key for private layer '{layer_name}'"))?;
    let (old_key_id, new_key) = (old_key.key_id(), LayerKey::generate());
    let new_key_id = new_key.key_id();
    let next_epoch =
        layer_rec.wrapped_keys.iter().filter(|w| w.is_signed()).map(|w| w.key_epoch).max().unwrap_or(0).saturating_add(1);
    let (local_peer_id, my_box_pub) = (repo.global_cfg.peer.id.clone(), repo.global_cfg.peer.box_public_bytes()?);
    let sign_wk = |mut wk: layr_objects::WrappedLayerKey| -> Result<layr_objects::WrappedLayerKey> {
        wk.key_epoch = next_epoch;
        repo.sign_layer_wrap(&mut wk, layer_name, &new_key_id, &layer_rec.paths)?;
        Ok(wk)
    };
    let mut new_wrapped_keys = vec![sign_wk(wrap_layer_key(&new_key, layer_name, &local_peer_id, &my_box_pub)?)?];
    let mut authorized_set = BTreeSet::new();
    for peer in load_merged_peers(repo).into_values() {
        if peer.peer_id != local_peer_id && has_layer_cap_for_project(&peer, &repo.project, layer_name) {
            let peer_box_pub = decode_box_public(&peer.pub_box)?;
            new_wrapped_keys.push(sign_wk(wrap_layer_key(&new_key, layer_name, &peer.peer_id, &peer_box_pub)?)?);
            authorized_set.insert(peer.peer_id);
        }
    }
    let revoked_peers: Vec<_> = layer_rec
        .wrapped_keys
        .iter()
        .filter(|wk| wk.peer_id != local_peer_id && !authorized_set.contains(&wk.peer_id))
        .map(|wk| wk.peer_id.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let (history_path, archived_key_count) = repo.archive_layer_key(layer_name, old_key)?;
    let wrapped_json = to_string(&new_wrapped_keys)?;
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
        archived_key_count,
        authorized_peers: authorized_set.into_iter().collect(),
        revoked_peers,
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
    if layer_name == layr_core::MAIN_LAYER {
        return true;
    }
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
pub fn register_peer_in_home(home: &Path, project_opt: Option<&str>, peer: &PeerRecord) -> Result<()> {
    let home_db = open_home_peers_db(home)?;
    register_peer(&home_db, peer)?;

    match project_opt {
        Some(project) => {
            let db_path = project_db_path(home, project);
            if db_path.is_file() {
                register_peer(&ProjectDb::open(&db_path)?, peer)?;
            }
        }
        None => {
            let _ = for_each_project_db(home, |pdb| {
                let _ = register_peer(&pdb, peer);
                Ok(())
            });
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
    find_peer_cached(home, project_opt, peer_id, None)
}

pub(crate) fn find_peer_cached(
    home: &Path,
    project_opt: Option<&str>,
    peer_id: &str,
    cached_db: Option<&Mutex<Option<ProjectDb>>>,
) -> Result<Option<PeerRecord>> {
    if let Ok(cfg) = GlobalConfig::load_or_init(home)
        && cfg.peer.id == peer_id
    {
        return Ok(Some(PeerRecord {
            peer_id: cfg.peer.id,
            name: cfg.peer.name,
            pub_sign: cfg.peer.sign_public_b64,
            pub_box: cfg.peer.box_public_b64,
            caps: vec!["read".into(), "write".into(), "admin".into(), "run".into()],
            added_at: 0,
        }));
    }
    let home_db_path = home.join("peers.sqlite");
    if home_db_path.is_file() {
        let db = match cached_db {
            Some(slot) => {
                let mut g = unpoison(slot.lock());
                match &*g {
                    Some(db) => db.clone(),
                    None => g.insert(ProjectDb::open_existing(&home_db_path)?).clone(),
                }
            }
            None => ProjectDb::open(&home_db_path)?,
        };
        return get_peer(&db, peer_id);
    }
    if let Some(slot) = cached_db {
        *unpoison(slot.lock()) = None;
    }
    let in_project = |project: &str| -> Option<PeerRecord> {
        let db_path = project_db_path(home, project);
        db_path
            .is_file()
            .then(|| ProjectDb::open_existing(&db_path).and_then(|db| get_peer(&db, peer_id)).ok().flatten())
            .flatten()
    };
    if let Some(project) = project_opt {
        return Ok(in_project(project));
    }
    let mut merged = Repo::list_projects(home).unwrap_or_default().iter().filter_map(|p| in_project(p)).reduce(|mut a, b| {
        a.caps.extend(b.caps);
        a
    });
    if let Some(ref mut rec) = merged {
        rec.caps =
            rec.caps.iter().filter(|c| *c != "admin" && *c != "layer:*").cloned().collect::<BTreeSet<_>>().into_iter().collect();
    }
    Ok(merged)
}

/// Ed25519 request authentication headers attached to every peer HTTP request.
#[derive(Clone, Debug)]
pub struct RequestAuthHeaders {
    pub peer_id: String,
    pub ts: String,
    pub sig: String,
}

/// Canonical domain-separated signing payload covering method, path+query, timestamp, and body hash.
pub fn canonical_request_payload(method: &str, path_and_query: &str, ts: &str, body: &[u8]) -> Vec<u8> {
    let body_hash = blake3::hash(body).to_hex();
    format!("layr:v2:req\n{}\n{}\n{}\n{}", method.to_ascii_uppercase(), path_and_query, ts.trim(), body_hash).into_bytes()
}

/// Sign an outgoing HTTP request with the local peer's Ed25519 key.
pub fn sign_request(local_peer: &LocalPeerConfig, method: &str, path_and_query: &str, body: &[u8]) -> Result<RequestAuthHeaders> {
    let ts = now_unix().to_string();
    let msg = canonical_request_payload(method, path_and_query, &ts, body);
    let sig = local_peer.sign_bytes(&msg)?;
    Ok(RequestAuthHeaders { peer_id: local_peer.id.clone(), ts, sig })
}

fn is_fresh_timestamp(now: i64, ts: i64) -> bool {
    now.abs_diff(ts) <= MAX_CLOCK_SKEW_SECS as u64
}

pub(crate) fn precheck_request_headers(ts_str: &str, sig_b64: &str) -> Result<()> {
    let ts: i64 = ts_str.trim().parse().map_err(|_| anyhow!("invalid X-Layr-Ts timestamp header"))?;
    let now = now_unix();
    if !is_fresh_timestamp(now, ts) {
        bail!("request timestamp expired or skewed by {}s (max {MAX_CLOCK_SKEW_SECS}s)", now.abs_diff(ts));
    }
    decode_b64_array::<64>(sig_b64.trim(), "X-Layr-Sig")?;
    Ok(())
}

pub(crate) fn precheck_method_cap(peer: &PeerRecord, method: &str, path: &str) -> Result<()> {
    let need = if method == "PUT" || (method == "POST" && (path.ends_with("/push") || path == "/v2/objects/batch-put")) {
        Some("write")
    } else if method == "POST" && path.ends_with("/run") {
        Some("run")
    } else {
        None
    };
    if let Some(cap) = need
        && !has_cap(peer, cap)
    {
        bail!("peer '{}' lacks required capability '{cap}'", peer.peer_id);
    }
    Ok(())
}

pub(crate) fn check_remote_run_caps<'a>(
    peer: &PeerRecord,
    project: &str,
    save_caches: bool,
    layer_names: impl IntoIterator<Item = &'a str>,
) -> Result<()> {
    if save_caches && !has_cap(peer, "write") {
        bail!("peer '{}' lacks required capability 'write' for save_caches", peer.peer_id);
    }
    for lname in layer_names {
        if lname == "main" || !has_layer_cap_for_project(peer, project, lname) {
            bail!("peer '{}' lacks layer capability for '{project}/{lname}'", peer.peer_id);
        }
    }
    Ok(())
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
    precheck_request_headers(ts_str, sig_b64)?;
    let msg = canonical_request_payload(method, path_and_query, ts_str.trim(), body);
    let ok = verify_peer_signature(&peer.pub_sign, &msg, sig_b64.trim())?;
    if !ok {
        bail!("invalid Ed25519 signature for peer '{}'", peer.peer_id);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamp_freshness_boundaries_and_overflow_safety() {
        let now = 1_750_000_000i64;
        for (ts, expected) in [
            (now, true),
            (now - MAX_CLOCK_SKEW_SECS, true),
            (now + MAX_CLOCK_SKEW_SECS, true),
            (now - MAX_CLOCK_SKEW_SECS - 1, false),
            (now + MAX_CLOCK_SKEW_SECS + 1, false),
            (i64::MIN, false),
            (i64::MIN + now, false),
            (i64::MAX, false),
        ] {
            assert_eq!(is_fresh_timestamp(now, ts), expected, "ts={ts}");
        }
        let fresh = now_unix().to_string();
        assert!(precheck_request_headers("0", &base64_64()).is_err());
        assert!(precheck_request_headers(&fresh, "not-valid-sig").is_err());
        assert!(precheck_request_headers(&fresh, &base64_64()).is_ok());
    }

    fn base64_64() -> String {
        use base64::Engine as _;
        base64::engine::general_purpose::STANDARD.encode([0u8; 64])
    }

    #[test]
    fn remote_run_caps_enforce_write_and_layer_permissions() {
        let mk_peer = |caps: &[&str]| PeerRecord {
            peer_id: "p1".into(),
            name: "p1".into(),
            pub_sign: String::new(),
            pub_box: String::new(),
            caps: caps.iter().map(|s| (*s).to_owned()).collect(),
            added_at: 0,
        };
        let run_only = mk_peer(&["read", "run"]);
        assert!(check_remote_run_caps(&run_only, "demo", false, []).is_ok());
        assert!(check_remote_run_caps(&run_only, "demo", true, []).is_err(), "save_caches requires write cap");
        assert!(
            check_remote_run_caps(&run_only, "demo", false, ["secrets"]).is_err(),
            "private layer requires matching layer cap"
        );
        let with_layer = mk_peer(&["read", "write", "run", "layer:demo/secrets"]);
        assert!(check_remote_run_caps(&with_layer, "demo", true, ["secrets"]).is_ok());
        assert!(check_remote_run_caps(&with_layer, "other", true, ["secrets"]).is_err());
        assert!(check_remote_run_caps(&with_layer, "demo", false, ["main"]).is_err(), "main cannot be passed as private layer");
    }
}
