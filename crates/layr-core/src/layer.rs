//! Stacked `Layer` path routing and key management (ADR-0003).

use crate::config::LocalPeerConfig;
use crate::model::{now_unix, LayerRecord, LayerVisibility};
use crate::repo::Repo;
use anyhow::{anyhow, bail, Result};
use globset::{Glob, GlobSet, GlobSetBuilder};
use layr_objects::{unwrap_layer_key, wrap_layer_key, GitOid, LayerKey, ObjectId, Tree};
use rusqlite::{params, OptionalExtension};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

/// Validated DB update produced by `prepare_declared_layers_sync` and applied atomically in a tx.
pub(crate) enum LayerSyncOp {
    UpsertGit { name: String, paths: Vec<String>, insert_remote: Option<String>, local_remote: Option<String> },
    UpdateEncryptedPaths { name: String, vis: LayerVisibility, paths: Vec<String> },
}

/// Canonical name of the base public Git-backed layer.
pub const MAIN_LAYER: &str = "main";

/// Maps relative workspace file paths to their owning `Layer` (upper private layers
/// match first; unmatched paths belong to base `Layer("main")`).
pub struct LayerRouter {
    rules: Vec<(String, GlobSet)>,
    /// Literal prefix before the first glob metacharacter for each non-`main` pattern.
    /// Sound over-approximation for `globset` (including cross-slash `*` and brace groups).
    raw_prefixes: Vec<String>,
}

impl LayerRouter {
    pub fn from_layers(layers: &[LayerRecord]) -> Result<Self> {
        let mut ordered: Vec<&LayerRecord> = layers.iter().filter(|l| l.name != MAIN_LAYER).collect();
        // Deterministic v2.6.4-compatible order across all peers: encrypted layers take priority
        // over `git` layers, ordered alphabetically by layer name.
        ordered.sort_by(|a, b| {
            (!a.visibility.is_encrypted())
                .cmp(&(!b.visibility.is_encrypted()))
                .then_with(|| a.name.cmp(&b.name))
        });
        let mut rules = Vec::new();
        let mut raw_prefixes = Vec::new();
        for layer in ordered {
            let mut builder = GlobSetBuilder::new();
            for pat in &layer.paths {
                builder.add(Glob::new(pat)?);
                raw_prefixes.push(glob_literal_prefix(pat).to_string());
            }
            rules.push((layer.name.clone(), builder.build()?));
        }
        Ok(Self { rules, raw_prefixes })
    }

    pub fn layer_for_path(&self, rel_path: &str) -> &str {
        let norm = rel_path.trim_start_matches("./");
        for (name, set) in &self.rules {
            if set.is_match(norm) { return name.as_str(); }
        }
        MAIN_LAYER
    }

    pub fn could_match_dir(&self, dir_rel: &str) -> bool {
        let d = format!("{}/", dir_rel.trim_start_matches("./").trim_matches('/'));
        self.raw_prefixes.iter().any(|lit| lit.is_empty() || d.starts_with(lit.as_str()) || lit.starts_with(&d))
    }
}

/// Unwrap all encrypted layer keys (`private` and `asset`) authorized for the local peer.
pub fn unlock_peer_layers(
    layers: &[LayerRecord],
    local_peer: &LocalPeerConfig,
) -> Result<BTreeMap<String, LayerKey>> {
    let my_sec = local_peer.box_secret_bytes()?;
    let mut keys = BTreeMap::new();
    for layer in layers {
        if !layer.visibility.is_encrypted() {
            continue;
        }
        if let Some(wrapped) = layer.wrapped_keys.iter().find(|w| w.peer_id == local_peer.id) {
            let key = unwrap_layer_key(wrapped, &layer.name, &my_sec)
                .map_err(|e| anyhow!("unlock layer '{}': {e}", layer.name))?;
            if wrapped.signer_peer_id.is_some()
                && let Some(ref expected_kid) = layer.key_id
                && key.key_id() != *expected_kid
            {
                // Skip a mismatched signed layer without breaking unrelated healthy layers.
                continue;
            }
            keys.insert(layer.name.clone(), key);
        }
    }
    Ok(keys)
}

impl Repo {
    /// Sign `wk` with the local peer's Ed25519 key over `(project, layer, kid, paths)`.
    pub fn sign_layer_wrap(&self, wk: &mut layr_objects::WrappedLayerKey, layer_name: &str, kid: &str, paths: &[String]) -> Result<()> {
        let payload = wk.rotation_signature_payload(&self.project, layer_name, kid, paths);
        wk.signer_peer_id = Some(self.global_cfg.peer.id.clone());
        wk.signature_b64 = Some(self.global_cfg.peer.sign_bytes(payload.as_bytes())?);
        wk.signed_paths = Some(paths.to_vec());
        Ok(())
    }

    /// Wrap and sign the active encrypted layer key for `peer_id` (preserving current `key_epoch`).
    pub fn grant_layer_to_peer(&self, layer_name: &str, peer_id: &str, peer_box_pub: &[u8; 32]) -> Result<()> {
        let layers = self.list_layers()?;
        let mut layer = layers.iter().find(|l| l.name == layer_name).cloned()
            .ok_or_else(|| anyhow!("layer '{layer_name}' not found"))?;
        if !layer.visibility.is_encrypted() {
            bail!("layer '{layer_name}' is not encrypted and does not need a key grant");
        }
        let keys = unlock_peer_layers(&layers, &self.global_cfg.peer)?;
        let key = keys.get(layer_name)
            .ok_or_else(|| anyhow!("local peer does not hold key for layer '{layer_name}'"))?;
        let mut wrapped = wrap_layer_key(key, layer_name, peer_id, peer_box_pub)?;
        wrapped.key_epoch = layer.wrapped_keys.iter().map(|w| w.key_epoch).max().unwrap_or(0);
        // Always sign over the actual active key's ID and heal stale v2.6.4 `layers.key_id`.
        let kid = key.key_id();
        self.sign_layer_wrap(&mut wrapped, layer_name, &kid, &layer.paths)?;
        layer.wrapped_keys.retain(|w| w.peer_id != peer_id);
        layer.wrapped_keys.push(wrapped);
        self.db.write(|tx| {
            tx.execute(
                "UPDATE layers SET key_id = ?1, wrapped_keys_json = ?2 WHERE name = ?3",
                params![kid, serde_json::to_string(&layer.wrapped_keys)?, layer_name],
            )?;
            Ok(())
        })
    }

    /// Re-sign any `WrappedLayerKey` entries previously signed by the local peer when `paths`
    /// change locally via `layr.toml` so S3/peer sync signatures stay valid across path updates.
    pub(crate) fn resign_local_wrapped_keys_tx(
        &self,
        tx: &rusqlite::Transaction<'_>,
        layer_name: &str,
        new_paths: &[String],
    ) -> Result<()> {
        let row: Option<(Option<String>, String)> = tx
            .query_row(
                "SELECT key_id, wrapped_keys_json FROM layers WHERE name = ?1",
                params![layer_name],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((Some(kid), wk_json)) = row else { return Ok(()); };
        let mut wks: Vec<layr_objects::WrappedLayerKey> = serde_json::from_str(&wk_json).unwrap_or_default();
        let mut changed = false;
        for wk in &mut wks {
            if wk.signer_peer_id.as_deref() == Some(self.global_cfg.peer.id.as_str()) {
                self.sign_layer_wrap(wk, layer_name, &kid, new_paths)?;
                changed = true;
            }
        }
        if changed {
            tx.execute(
                "UPDATE layers SET wrapped_keys_json = ?1 WHERE name = ?2",
                params![serde_json::to_string(&wks)?, layer_name],
            )?;
        }
        Ok(())
    }

    /// Append `key` (base64) to `<project>/keys/<layer>.history.json` (deduplicated, atomic 0600)
    /// so pre-rotation private commits remain readable and retired `key_id`s are never replayed.
    pub fn archive_layer_key(&self, layer_name: &str, key: &LayerKey) -> Result<(PathBuf, usize)> {
        if layer_name.is_empty() || layer_name == MAIN_LAYER || layer_name.contains(['/', '\\']) || layer_name.contains("..") {
            bail!("invalid private layer name '{layer_name}'");
        }
        let keys_dir = self.project_dir.join("keys");
        fs::create_dir_all(&keys_dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&keys_dir, fs::Permissions::from_mode(0o700));
        }
        let history_path = keys_dir.join(format!("{layer_name}.history.json"));
        let mut history: Vec<String> = if history_path.is_file() {
            let raw = fs::read_to_string(&history_path)?;
            serde_json::from_str(&raw).map_err(|e| anyhow!("corrupt key history file '{}': {e}", history_path.display()))?
        } else {
            Vec::new()
        };
        let key_b64 = key.to_base64();
        if !history.iter().any(|k| k == &key_b64) {
            history.push(key_b64);
        }
        let tmp_path = keys_dir.join(format!(".{layer_name}.history.tmp.{}.{}", std::process::id(), rand::random::<u32>()));
        fs::write(&tmp_path, serde_json::to_vec_pretty(&history)?)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o600));
        }
        fs::rename(&tmp_path, &history_path)?;
        Ok((history_path, history.len()))
    }

    /// Load archived historical keys for `layer_name` from `<project>/keys/<layer>.history.json` (newest first).
    pub fn layer_key_history(&self, layer_name: &str) -> Vec<LayerKey> {
        if layer_name.is_empty() || layer_name == MAIN_LAYER || layer_name.contains(['/', '\\']) || layer_name.contains("..") {
            return Vec::new();
        }
        let path = self.project_dir.join("keys").join(format!("{layer_name}.history.json"));
        let Ok(raw) = fs::read_to_string(&path) else { return Vec::new(); };
        let Ok(list) = serde_json::from_str::<Vec<String>>(&raw) else { return Vec::new(); };
        list.into_iter().rev().filter_map(|s| LayerKey::from_base64(&s).ok()).collect()
    }

    /// Return all decryption keys per encrypted layer: active key first, then archived history keys newest-first.
    pub fn all_layer_keys(&self) -> Result<BTreeMap<String, Vec<LayerKey>>> {
        let active = self.layer_keys()?;
        let mut out: BTreeMap<String, Vec<LayerKey>> = BTreeMap::new();
        for layer in self.list_layers()? {
            if !layer.visibility.is_encrypted() { continue; }
            let mut ks = Vec::new();
            if let Some(k) = active.get(&layer.name) { ks.push(k.clone()); }
            for hk in self.layer_key_history(&layer.name) {
                if !ks.iter().any(|x| x == &hk) { ks.push(hk); }
            }
            if !ks.is_empty() { out.insert(layer.name, ks); }
        }
        Ok(out)
    }

    /// Decrypt an encrypted pool object trying `active_key` first, then archived history keys.
    pub fn get_private_object_any_key(
        &self,
        layer_name: &str,
        kind: &str,
        oid: &ObjectId,
        active_key: Option<&LayerKey>,
    ) -> Result<Vec<u8>> {
        let mut last_err = None;
        if let Some(k) = active_key {
            match self.pool.get_private_object(k, layer_name, kind, oid) {
                Ok(b) => return Ok(b),
                Err(e) => last_err = Some(e),
            }
        }
        for hk in self.layer_key_history(layer_name) {
            if active_key.is_some_and(|ak| ak == &hk) { continue; }
            match self.pool.get_private_object(&hk, layer_name, kind, oid) {
                Ok(b) => return Ok(b),
                Err(e) => last_err = Some(e),
            }
        }
        Err(last_err.unwrap_or_else(|| anyhow!("missing key for encrypted layer '{layer_name}'")))
    }

    /// Trust-boundary layer merge for wire sync and pairing (`protocol.rs` / `pairing.rs`):
    /// enforces immutable visibility, preserves existing `remote_url` and non-empty `paths_json`,
    /// strips unverified `key_epoch`/signature metadata on untrusted peer additions so foreign
    /// entries cannot poison future rotations, and only updates existing `key_id` / peer
    /// `wrapped_keys` when cryptographically authenticated (`allow_key_update`).
    pub fn merge_wire_layer_tx(tx: &rusqlite::Transaction<'_>, layer: &LayerRecord, allow_key_update: bool, replace_all_keys: bool, allow_widen_paths: bool) -> Result<()> {
        if layer.name == MAIN_LAYER && layer.visibility != LayerVisibility::Public { bail!("layer 'main' must be public"); }
        let existing: Option<(String, Option<String>, String, String)> = tx
            .query_row("SELECT visibility, key_id, wrapped_keys_json, paths_json FROM layers WHERE name = ?1", params![layer.name], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .optional()?;
        if let Some((ex_vis_s, ex_key_id, ex_wk_json, ex_paths_json)) = existing {
            if LayerVisibility::from_str(&ex_vis_s) != layer.visibility {
                bail!("cannot change existing layer '{}' visibility from '{ex_vis_s}' to '{}'", layer.name, layer.visibility.as_str());
            }
            let same_kid = ex_key_id.is_some() && ex_key_id == layer.key_id;
            let merged_keys: Vec<layr_objects::WrappedLayerKey> = if allow_key_update && replace_all_keys && !layer.wrapped_keys.is_empty() {
                layer.wrapped_keys.clone()
            } else {
                let mut cur: Vec<layr_objects::WrappedLayerKey> = serde_json::from_str(&ex_wk_json).unwrap_or_default();
                for wk in &layer.wrapped_keys {
                    if allow_key_update {
                        cur.retain(|x| x.peer_id != wk.peer_id);
                        cur.push(wk.clone());
                    } else if let Some(pos) = cur.iter().position(|x| x.peer_id == wk.peer_id) {
                        let wk_signed = wk.signer_peer_id.is_some() && wk.signature_b64.is_some();
                        let cur_wk = &cur[pos];
                        let cur_signed = cur_wk.signer_peer_id.is_some() && cur_wk.signature_b64.is_some();
                        let wider_sig = match (&cur_wk.signed_paths, &wk.signed_paths) {
                            (Some(cp), Some(wp)) => wp.len() > cp.len() && cp.iter().all(|p| wp.contains(p)),
                            (None, Some(_)) => true,
                            _ => false,
                        };
                        if same_kid && wk_signed && wk.key_epoch >= cur_wk.key_epoch && (!cur_signed || wider_sig) { cur[pos] = wk.clone(); }
                    } else if same_kid || ex_key_id.is_none() || layer.key_id.is_none() {
                        let mut sanitized = wk.clone();
                        if sanitized.signature_b64.is_none() || sanitized.signer_peer_id.is_none() { sanitized.key_epoch = 0; }
                        cur.push(sanitized);
                    }
                }
                cur
            };
            let ex_paths: Vec<String> = serde_json::from_str(&ex_paths_json).unwrap_or_default();
            let is_widening = allow_widen_paths && !ex_paths.is_empty() && layer.paths.len() > ex_paths.len() && ex_paths.iter().all(|p| layer.paths.contains(p));
            let paths = if (ex_paths.is_empty() && !layer.paths.is_empty()) || is_widening { &layer.paths } else { &ex_paths };
            let key_id = if allow_key_update { layer.key_id.as_ref().or(ex_key_id.as_ref()) } else { ex_key_id.as_ref().or(layer.key_id.as_ref()) };
            tx.execute("UPDATE layers SET key_id = ?1, wrapped_keys_json = ?2, paths_json = ?3 WHERE name = ?4",
                params![key_id, serde_json::to_string(&merged_keys)?, serde_json::to_string(paths)?, layer.name])?;
        } else {
            tx.execute(
                "INSERT INTO layers(name, visibility, key_id, wrapped_keys_json, paths_json, remote_url, created_at) VALUES(?1, ?2, ?3, ?4, ?5, NULL, ?6)",
                params![layer.name, layer.visibility.as_str(), layer.key_id, serde_json::to_string(&layer.wrapped_keys)?, serde_json::to_string(&layer.paths)?, layer.created_at],
            )?;
        }
        Ok(())
    }

    pub fn sync_declared_layers_from_config(&self, line_path: Option<&Path>) -> Result<Vec<LayerRecord>> {
        self.sync_declared_layers_with_remote_trust(line_path, false)
    }

    /// True if `oid` in `layer_name` can be read with local keys (always true for Git-backed layers).
    pub fn is_layer_head_readable(&self, layer_name: &str, oid: &str) -> bool {
        if layer_name == MAIN_LAYER || self.layer_uses_git_objects(layer_name) { return true; }
        self.get_commit(oid).ok().flatten().is_some_and(|c| self.read_commit_files(&c).is_ok())
    }

    pub(crate) fn overlay_config_layers(&self, db_layers: &[LayerRecord], cfg: &crate::config::RepoConfig) -> Vec<LayerRecord> {
        let mut layers = db_layers.to_vec();
        for (name, decl) in &cfg.layers {
            if name == MAIN_LAYER || decl.paths.is_empty() { continue; }
            let ex_vis = layers.iter().find(|l| l.name == *name).map(|l| l.visibility.clone());
            let Some(vis) = resolve_decl_vis(&decl.visibility, ex_vis.as_ref()) else { continue; };
            // Only skip a non-encrypted declaration that would shadow an existing DB encrypted layer;
            // encrypted declarations are never dropped so private files can never fall through to `main`.
            if !vis.is_encrypted() && db_layers.iter().any(|o| {
                o.name != MAIN_LAYER && o.name != *name && !o.paths.is_empty() && o.visibility.is_encrypted()
                    && decl.paths.iter().any(|p| o.paths.iter().any(|op| globs_may_overlap(p, op)))
            }) { continue; }
            if let Some(ex) = layers.iter_mut().find(|l| l.name == *name) {
                match (ex.visibility.is_encrypted(), vis.is_encrypted()) {
                    (true, true) => {
                        for p in &decl.paths { if !ex.paths.contains(p) { ex.paths.push(p.clone()); } }
                    }
                    (false, true) => {
                        *ex = LayerRecord { name: name.clone(), visibility: vis, key_id: None, wrapped_keys: Vec::new(), paths: decl.paths.clone(), remote_url: None, created_at: 0 };
                    }
                    (true, false) => {}
                    (false, false) if ex.visibility == vis => { ex.paths = decl.paths.clone(); }
                    (false, false) => {}
                }
            } else {
                layers.push(LayerRecord { name: name.clone(), visibility: vis, key_id: None, wrapped_keys: Vec::new(), paths: decl.paths.clone(), remote_url: None, created_at: 0 });
            }
        }
        layers
    }

    /// Resolve initial layer heads for a new workspace (shared by native `line_new` and live FUSE):
    /// attaches `main_oid` plus all latest readable upper layers, excluding encrypted layers only when `!include_private`.
    pub fn resolve_initial_layer_heads(&self, main_oid: Option<String>, include_private: bool) -> Result<std::collections::BTreeMap<String, String>> {
        let mut layer_heads = std::collections::BTreeMap::new();
        if let Some(oid) = main_oid { layer_heads.insert(MAIN_LAYER.to_string(), oid); }
        let keys = self.layer_keys()?;
        for layer in self.list_layers()? {
            if layer.name == MAIN_LAYER { continue; }
            if layer.visibility.is_encrypted() && (!include_private || !keys.contains_key(&layer.name)) { continue; }
            if let Some(r) = self.get_ref(&layer.name, &format!("refs/layers/{}/heads/main", layer.name))?
                && self.is_layer_head_readable(&layer.name, &r.target_oid)
            {
                layer_heads.insert(layer.name, r.target_oid);
            }
        }
        Ok(layer_heads)
    }

    fn resolve_committed_layr_toml(&self, root_tree: &GitOid, commit_oid: &str, tolerate_parse_err: bool) -> Result<Option<Option<GitOid>>> {
        let mut tree_stack = vec![*root_tree];
        let mut remaining = std::collections::VecDeque::from(["layr.toml".to_string()]);
        let mut hops = 0usize;
        while let Some(comp) = remaining.pop_front() {
            if comp.is_empty() || comp == "." { continue; }
            if comp == ".." {
                if tree_stack.len() <= 1 { return Ok(Some(None)); }
                tree_stack.pop();
                continue;
            }
            let cur_tree = *tree_stack.last().expect("root tree");
            let (kind, raw) = self.pool.get_git_object(&cur_tree)?;
            if kind != layr_objects::GitObjKind::Tree { bail!("expected git tree at {}, got {kind:?}", cur_tree.to_hex()); }
            let Some((oid, mode)) = layr_objects::find_git_tree_entry(&raw, &comp)? else {
                if hops == 0 { return Ok(Some(None)); }
                return if tolerate_parse_err { Ok(None) } else { bail!("dangling committed layr.toml symlink component '{comp}' at {}", crate::short_oid(commit_oid)) };
            };
            if mode == 0o120000 {
                hops += 1;
                if hops > 8 {
                    return if tolerate_parse_err { Ok(None) } else { bail!("committed layr.toml symlink loop at {}", crate::short_oid(commit_oid)) };
                }
                let (bkind, link_bytes) = self.pool.get_git_object(&oid)?;
                if bkind != layr_objects::GitObjKind::Blob { bail!("expected git blob for layr.toml symlink at {}", crate::short_oid(commit_oid)); }
                let target = match std::str::from_utf8(&link_bytes) {
                    Ok(s) => s,
                    Err(_) if tolerate_parse_err => return Ok(None),
                    Err(e) => bail!("committed layr.toml symlink at {} is not valid UTF-8: {e}", crate::short_oid(commit_oid)),
                };
                if target.starts_with('/') || target.is_empty() { return Ok(Some(None)); }
                if target.ends_with('/') { remaining.push_front(".".to_string()); }
                for part in target.split('/').rev() {
                    if !part.is_empty() { remaining.push_front(part.to_string()); }
                }
                continue;
            }
            if remaining.is_empty() {
                return Ok(Some(if mode == 0o040000 || mode == 0o160000 { None } else { Some(oid) }));
            }
            if mode == 0o040000 {
                tree_stack.push(oid);
            } else {
                return if tolerate_parse_err { Ok(None) } else { bail!("non-directory committed layr.toml symlink component '{comp}' at {}", crate::short_oid(commit_oid)) };
            }
        }
        Ok(Some(None))
    }

    /// Load ONLY tracked `layr.toml` inside `commit_oid` (no project-local merge). Missing Git objects
    /// / DB errors always propagate; `tolerate_parse_err` returns `Ok(None)` on malformed committed TOML.
    pub(crate) fn load_committed_tracked_config_opt(&self, conn: &rusqlite::Connection, commit_oid: &str, tolerate_parse_err: bool) -> Result<Option<crate::config::RepoConfig>> {
        let tree_oid = match conn.query_row("SELECT tree_id FROM commits WHERE oid = ?1", params![commit_oid], |r| r.get::<_, String>(0)).optional()? {
            Some(tid) => GitOid::from_hex(&tid)?,
            None => match self.pool.get_git_object(&GitOid::from_hex(commit_oid)?) {
                Ok((layr_objects::GitObjKind::Commit, raw)) => layr_objects::decode_git_commit(&raw)?.tree,
                _ => bail!("commit '{}' not found while loading layr.toml", crate::short_oid(commit_oid)),
            },
        };
        let Some(opt_blob) = self.resolve_committed_layr_toml(&tree_oid, commit_oid, tolerate_parse_err)? else { return Ok(None); };
        let Some(blob_oid) = opt_blob else { return Ok(Some(crate::config::RepoConfig::default())); };
        let (bkind, bytes) = self.pool.get_git_object(&blob_oid)?;
        if bkind != layr_objects::GitObjKind::Blob { bail!("expected git blob for layr.toml at {}", crate::short_oid(commit_oid)); }
        let parsed = std::str::from_utf8(&bytes)
            .map_err(|e| anyhow!("layr.toml at {} is not valid UTF-8: {e}", crate::short_oid(commit_oid)))
            .and_then(|s| crate::config::RepoConfig::parse(s).map_err(|e| anyhow!("parse layr.toml at {}: {e}", crate::short_oid(commit_oid))));
        match parsed { Ok(c) => Ok(Some(c)), Err(_) if tolerate_parse_err => Ok(None), Err(e) => Err(e) }
    }

    /// Authoritative committed layers at `commit_oid` (defaulting to `refs/heads/main`):
    /// DB layers overlaid with committed `layr.toml` + project-local config. Missing Git objects and
    /// DB errors ALWAYS propagate; when `tolerate_parse_err` is true, malformed TOML in an
    /// already-committed `layr.toml` falls back to DB + local config so `status`/`snap -m fix` can recover.
    pub(crate) fn committed_layers_at_mode(&self, commit_oid: Option<&str>, tolerate_parse_err: bool) -> Result<Vec<LayerRecord>> {
        let db_layers = self.list_layers()?;
        let oid = match commit_oid {
            Some(o) => Some(o.to_string()),
            None => self.get_ref(MAIN_LAYER, "refs/heads/main")?.map(|r| r.target_oid),
        };
        let Some(oid) = oid else { return Ok(db_layers); };
        if self.get_line(MAIN_LAYER)?.is_some_and(|m| m.mount_kind == "lazy")
            && GitOid::from_hex(&oid).ok().is_some_and(|go| !self.pool.has_git(&go))
        {
            return Ok(db_layers);
        }
        let mut cfg = self.db.read(|conn| self.load_committed_tracked_config_opt(conn, &oid, tolerate_parse_err))?.unwrap_or_default();
        self.merge_project_local_config(&mut cfg)?;
        Ok(self.overlay_config_layers(&db_layers, &cfg))
    }

    /// Find the committed `main`-layer HEAD for workspace `root` (canonicalizing for macOS `/var`).
    fn line_head_for_root(&self, root: &Path) -> Result<Option<String>> {
        let r_canon = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        Ok(self.list_lines()?.into_iter()
            .find(|l| fs::canonicalize(&l.path).unwrap_or_else(|_| PathBuf::from(&l.path)) == r_canon)
            .and_then(|l| l.layer_heads.get(MAIN_LAYER).cloned()))
    }

    /// Union `extra` encrypted layers/patterns into `base` (never dropping or narrowing an encrypted
    /// declaration; on a same-name visibility collision with a non-encrypted layer, encrypted wins!).
    fn union_encrypted_layers(base: &mut Vec<LayerRecord>, extra: Vec<LayerRecord>) {
        for l in extra {
            if let Some(ex) = base.iter_mut().find(|e| e.name == l.name) {
                match (ex.visibility.is_encrypted(), l.visibility.is_encrypted()) {
                    (true, true) => {
                        for p in l.paths { if !ex.paths.contains(&p) { ex.paths.push(p); } }
                    }
                    (false, true) => { *ex = l; }
                    _ => {}
                }
            } else {
                base.push(l);
            }
        }
    }

    fn verify_tracked_encrypted_declarations_preserved(
        old_cfg: &crate::config::RepoConfig,
        new_cfg: &crate::config::RepoConfig,
        fallback_vis: &[LayerRecord],
    ) -> Result<()> {
        for (tname, tdecl) in &old_cfg.layers {
            if tname == MAIN_LAYER || tdecl.paths.is_empty() { continue; }
            let ex_vis = fallback_vis.iter().find(|l| l.name == *tname).map(|l| l.visibility.clone());
            let Some(tvis) = resolve_decl_vis(&tdecl.visibility, ex_vis.as_ref()) else { continue; };
            if !tvis.is_encrypted() { continue; }
            let Some(wdecl) = new_cfg.layers.get(tname) else {
                bail!("refusing layer routing change that removes encrypted layer '{tname}' from tracked layr.toml");
            };
            if let Some(wvis) = resolve_decl_vis(&wdecl.visibility, Some(&tvis)) && wvis != tvis {
                bail!("cannot change existing layer '{tname}' visibility from '{}' to '{}' without migrating history", tvis.as_str(), wvis.as_str());
            }
            if !tdecl.paths.iter().all(|p| wdecl.paths.contains(p)) {
                bail!("refusing layer routing change that narrows encrypted layer '{tname}' patterns in tracked layr.toml");
            }
        }
        Ok(())
    }

    /// Read-only effective layers for a line workspace: starts from authoritative committed layers
    /// (`main` HEAD unioned with this line's committed HEAD) and overlays `root/layr.toml` +
    /// `<project_dir>/layr.toml` so locally deleting or shrinking `layr.toml` never drops encrypted routing.
    pub(crate) fn effective_layers_for_line(&self, root: &Path) -> Result<Vec<LayerRecord>> {
        let head = self.line_head_for_root(root)?;
        self.effective_layers_with_head(root, head.as_deref(), false)
    }

    /// Authoritative effective layers for an in-flight (possibly unregistered) `LineRecord`.
    /// Includes the line's explicit `main` commit head even before the line is inserted into SQLite,
    /// and fails closed if a workspace or project `layr.toml` exists but cannot be parsed.
    pub(crate) fn effective_layers_for_record(&self, line: &crate::model::LineRecord) -> Result<Vec<LayerRecord>> {
        self.effective_layers_with_head(Path::new(&line.path), line.layer_heads.get(MAIN_LAYER).map(String::as_str), true)
    }

    fn effective_layers_with_head(&self, root: &Path, line_head: Option<&str>, strict_cfg: bool) -> Result<Vec<LayerRecord>> {
        let mut base = self.committed_layers_at_mode(None, !strict_cfg)?;
        if let Some(lh) = line_head {
            Self::union_encrypted_layers(&mut base, self.committed_layers_at_mode(Some(lh), !strict_cfg)?);
        }
        let path_present = |p: &Path| -> Result<bool> {
            match fs::symlink_metadata(p) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
                Err(e) if strict_cfg => Err(anyhow!("read layr.toml at {}: {e}", p.display())),
                Err(_) => Ok(false),
                Ok(_) => match fs::metadata(p) {
                    Ok(m) if m.is_file() => Ok(true),
                    Ok(_) if strict_cfg => bail!("unreadable layr.toml at {}", p.display()),
                    Ok(_) => Ok(false),
                    Err(e) if strict_cfg => Err(anyhow!("read layr.toml at {}: {e}", p.display())),
                    Err(_) => Ok(false),
                },
            }
        };
        let ws_present = path_present(&root.join("layr.toml"))?;
        let proj_present = path_present(&self.project_dir.join("layr.toml"))?;
        if !ws_present && !proj_present {
            return Ok(base);
        }
        let cfg = match self.load_effective_config(Some(root)) {
            Ok(c) => c,
            Err(e) if strict_cfg => return Err(e),
            Err(_) => return Ok(base),
        };
        Ok(self.overlay_config_layers(&base, &cfg))
    }

    /// Guard merge/land/rebase/queue transitions against incoming `main` commits (including
    /// intermediate branch history!) that contain paths owned by an encrypted layer or narrow/drop
    /// an effective encrypted declaration. Always derives baseline from committed `old_main_head`.
    pub fn verify_main_commit_routing_safe(&self, _line: &crate::model::LineRecord, old_main_head: Option<&str>, candidate_main_oid: &str) -> Result<()> {
        let old_layers = self.committed_layers_at_mode(old_main_head, true)?;
        let old_router = LayerRouter::from_layers(&old_layers)?;
        let enc_names: std::collections::HashSet<&str> = old_layers.iter().filter(|l| l.visibility.is_encrypted()).map(|l| l.name.as_str()).collect();
        if !enc_names.is_empty() {
            let main_ref_oid = self.get_ref(MAIN_LAYER, "refs/heads/main")?.map(|r| r.target_oid);
            let mut old_anc = std::collections::HashSet::new();
            self.db.read(|conn| {
                for seed in [old_main_head, main_ref_oid.as_deref()].into_iter().flatten() {
                    if old_anc.insert(seed.to_string()) {
                        Repo::find_ancestor(conn, seed, usize::MAX, |oid| { old_anc.insert(oid.to_string()); Ok(None::<()>) })?;
                    }
                }
                Ok(())
            })?;
            let (mut seen, mut q) = (std::collections::HashSet::new(), std::collections::VecDeque::from([candidate_main_oid.to_string()]));
            while let Some(cur) = q.pop_front() {
                if old_anc.contains(&cur) || !seen.insert(cur.clone()) { continue; }
                let (layr_objects::GitObjKind::Commit, raw) = self.pool.get_git_object(&GitOid::from_hex(&cur)?)? else { continue };
                let gc = layr_objects::decode_git_commit(&raw)?;
                for p in self.read_git_tree_entries(&gc.tree)?.into_keys() {
                    let owner = old_router.layer_for_path(&p);
                    if enc_names.contains(owner) {
                        bail!("refusing merge: incoming public commit '{}' contains path '{p}' owned by encrypted layer '{owner}'", crate::short_oid(&cur));
                    }
                }
                q.extend(gc.parents.into_iter().map(|p| p.to_hex()));
            }
        }
        let new_layers = self.committed_layers_at_mode(Some(candidate_main_oid), false)?;
        let old_tracked = match old_main_head {
            Some(oid) => self.db.read(|conn| self.load_committed_tracked_config_opt(conn, oid, true))?,
            None => None,
        };
        if let Some(ref oc) = old_tracked
            && let Some(nc) = self.db.read(|conn| self.load_committed_tracked_config_opt(conn, candidate_main_oid, false))?
        {
            Self::verify_tracked_encrypted_declarations_preserved(oc, &nc, &old_layers)?;
        }
        let changed = new_layers.len() != old_layers.len() || new_layers.iter().zip(&old_layers).any(|(a, b)| a.name != b.name || a.visibility != b.visibility || a.paths != b.paths);
        if changed { self.verify_layer_routing_preserved(&old_layers, &new_layers)?; }
        Ok(())
    }

    /// Validate `layr.toml` layer declarations without mutating SQLite; apply the returned ops
    /// inside an atomic transaction via `apply_prepared_layer_sync_tx`.
    /// Encrypted layer paths are strictly additive across all config sources (no narrowing).
    pub(crate) fn prepare_declared_layers_sync(&self, line_path: Option<&Path>, allow_committed_new_remote: bool) -> Result<Vec<LayerSyncOp>> {
        let cfg = self.load_effective_config(line_path)?;
        let local_cfg = self.load_project_local_config()?;
        let db_layers = self.list_layers()?;
        let mut existing_layers = self.committed_layers_at_mode(None, true)?;
        let line_head = match line_path { Some(lp) => self.line_head_for_root(lp)?, None => None };
        let tracked_committed = match line_head.as_deref() {
            Some(oid) => self.db.read(|conn| self.load_committed_tracked_config_opt(conn, oid, true))?,
            None => None,
        };
        let tracked_working = match line_path {
            Some(lp) if lp.join("layr.toml").is_file() => crate::config::RepoConfig::load(lp)?,
            _ => crate::config::RepoConfig::default(),
        };
        if let Some(ref tc) = tracked_committed {
            Self::union_encrypted_layers(&mut existing_layers, self.overlay_config_layers(&db_layers, tc));
            Self::verify_tracked_encrypted_declarations_preserved(tc, &tracked_working, &existing_layers)?;
        }
        let mut candidate = existing_layers.clone();
        let mut routing_changed = false;
        let mut ops = Vec::new();
        for (name, decl) in &cfg.layers {
            if name == MAIN_LAYER { continue; }
            if name.is_empty() || name == "." || name.contains('/') || name.contains('\\') || name.contains("..") {
                bail!("invalid layer name '{name}' in layr.toml");
            }
            let local_remote = local_cfg.layers.get(name).and_then(|d| d.remote.clone());
            let insert_remote = if allow_committed_new_remote { local_remote.clone().or_else(|| decl.remote.clone()) } else { local_remote.clone() };
            let in_db = db_layers.iter().any(|l| l.name == *name);
            if let Some(ex) = candidate.iter_mut().find(|l| l.name == *name) {
                let vis = resolve_decl_vis(&decl.visibility, Some(&ex.visibility)).unwrap();
                if ex.visibility != vis {
                    bail!("cannot change existing layer '{name}' visibility from '{}' to '{}' without migrating history", ex.visibility.as_str(), vis.as_str());
                }
                let mut paths_updated = false;
                if decl.paths_set && ex.paths != decl.paths {
                    let unchanged_old_subset = ex.visibility.is_encrypted()
                        && !decl.paths.is_empty()
                        && decl.paths.iter().all(|p| ex.paths.contains(p))
                        && tracked_committed.as_ref().and_then(|tc| tc.layers.get(name)).is_some_and(|td| td.paths == decl.paths)
                        && tracked_working.layers.get(name).is_some_and(|wd| wd.paths == decl.paths);
                    if !unchanged_old_subset && (!decl.paths.is_empty() || ex.visibility.is_encrypted()) {
                        ex.paths = decl.paths.clone();
                        routing_changed = true;
                        paths_updated = true;
                    }
                }
                if vis == LayerVisibility::Git && (paths_updated || !in_db || (local_remote.is_some() && ex.remote_url != local_remote)) {
                    ops.push(LayerSyncOp::UpsertGit { name: name.clone(), paths: ex.paths.clone(), insert_remote, local_remote });
                } else if vis.is_encrypted() && in_db && paths_updated {
                    ops.push(LayerSyncOp::UpdateEncryptedPaths { name: name.clone(), vis, paths: ex.paths.clone() });
                }
            } else if let Some(vis) = resolve_decl_vis(&decl.visibility, None) && (vis == LayerVisibility::Git || !decl.paths.is_empty()) {
                let rem = (vis == LayerVisibility::Git).then(|| decl.remote.clone()).flatten();
                candidate.push(LayerRecord { name: name.clone(), visibility: vis.clone(), key_id: None, wrapped_keys: Vec::new(), paths: decl.paths.clone(), remote_url: rem, created_at: 0 });
                routing_changed = true;
                if vis == LayerVisibility::Git {
                    ops.push(LayerSyncOp::UpsertGit { name: name.clone(), paths: decl.paths.clone(), insert_remote, local_remote });
                }
            }
        }
        if routing_changed { self.verify_layer_routing_preserved(&existing_layers, &candidate)?; }
        Ok(ops)
    }

    pub(crate) fn apply_prepared_layer_sync_tx(&self, tx: &rusqlite::Transaction<'_>, ops: &[LayerSyncOp]) -> Result<()> {
        if ops.is_empty() { return Ok(()); }
        let now = now_unix();
        for op in ops {
            match op {
                LayerSyncOp::UpsertGit { name, paths, insert_remote, local_remote } => {
                    tx.execute(
                        "INSERT INTO layers(name, visibility, key_id, wrapped_keys_json, paths_json, remote_url, created_at)
                         VALUES(?1, 'git', NULL, '[]', ?2, ?3, ?4)
                         ON CONFLICT(name) DO UPDATE SET
                           paths_json = CASE WHEN excluded.paths_json != '[]' THEN excluded.paths_json ELSE layers.paths_json END,
                           remote_url = COALESCE(?5, layers.remote_url)",
                        params![name, serde_json::to_string(paths)?, insert_remote, now, local_remote],
                    )?;
                }
                LayerSyncOp::UpdateEncryptedPaths { name, vis, paths } => {
                    if tx.execute("UPDATE layers SET paths_json = ?1 WHERE name = ?2 AND visibility = ?3", params![serde_json::to_string(paths)?, name, vis.as_str()])? > 0 {
                        self.resign_local_wrapped_keys_tx(tx, name, paths)?;
                    }
                }
            }
        }
        Ok(())
    }

    pub fn sync_declared_layers_with_remote_trust(&self, line_path: Option<&Path>, allow_committed_new_remote: bool) -> Result<Vec<LayerRecord>> {
        let ops = self.prepare_declared_layers_sync(line_path, allow_committed_new_remote)?;
        if !ops.is_empty() { self.db.write(|tx| self.apply_prepared_layer_sync_tx(tx, &ops))?; }
        Ok(self.list_layers()?.into_iter().filter(|l| l.visibility == LayerVisibility::Git).collect())
    }

    /// Zero-leak routing guard shared by config sync and wire/pairing layer merges:
    /// refuses any layer table change that removes/narrows an encrypted layer, re-routes tracked or
    /// uncommitted files, or introduces a higher-priority overlapping pattern.
    pub fn verify_layer_routing_preserved(&self, existing_layers: &[LayerRecord], candidate_layers: &[LayerRecord]) -> Result<()> {
        let new_router = LayerRouter::from_layers(candidate_layers)?;
        fn rank(l: &LayerRecord) -> (bool, &str) { (!l.visibility.is_encrypted(), l.name.as_str()) }
        for ex in existing_layers {
            if !ex.visibility.is_encrypted() { continue; }
            let Some(cl) = candidate_layers.iter().find(|c| c.name == ex.name) else {
                bail!("refusing layer routing change that removes encrypted layer '{}'", ex.name);
            };
            if cl.visibility != ex.visibility {
                bail!("cannot change existing layer '{}' visibility from '{}' to '{}' without migrating history", ex.name, ex.visibility.as_str(), cl.visibility.as_str());
            }
            if !ex.paths.iter().all(|p| cl.paths.contains(p)) {
                bail!("refusing layer routing change that narrows encrypted layer '{}' patterns", ex.name);
            }
        }
        for cl in candidate_layers {
            if cl.name == MAIN_LAYER || cl.paths.is_empty() { continue; }
            let paths_changed = existing_layers.iter().find(|e| e.name == cl.name).is_none_or(|e| e.paths != cl.paths);
            if !paths_changed { continue; }
            for other in candidate_layers {
                if other.name == MAIN_LAYER || other.name == cl.name || other.paths.is_empty() { continue; }
                let must_check = cl.visibility.is_encrypted()
                    || other.visibility.is_encrypted()
                    || (rank(cl) < rank(other) && existing_layers.iter().any(|e| e.name == other.name));
                if must_check {
                    for p_cl in &cl.paths {
                        for p_other in &other.paths {
                            if globs_may_overlap(p_cl, p_other) {
                                bail!("refusing layer '{}' pattern '{p_cl}' whose pattern overlaps layer '{}' pattern '{p_other}'", cl.name, other.name);
                            }
                        }
                    }
                }
            }
        }
        let keys = self.layer_keys()?;
        for line in self.list_lines_with_archived()? {
            for l in existing_layers {
                if l.name == MAIN_LAYER { continue; }
                let Some(oid) = line.layer_heads.get(&l.name) else { continue; };
                let Some(c) = self.get_commit(oid)? else { continue; };
                let paths: Vec<String> = if l.visibility.is_git_backed() || c.tree_id.len() == 40 {
                    self.read_git_tree_entries(&GitOid::from_hex(&c.tree_id)?)?.into_keys().collect()
                } else {
                    let tid = ObjectId::from_hex(&c.tree_id)?;
                    let raw = self.get_private_object_any_key(&l.name, "tree", &tid, keys.get(&l.name))
                        .map_err(|_| anyhow!("cannot verify layer routing change without key for encrypted layer '{}'", l.name))?;
                    Tree::decode(&raw)?.entries.into_keys().collect()
                };
                for p in paths {
                    let dst = new_router.layer_for_path(&p);
                    if dst != l.name { bail!("refusing layer routing change that moves tracked path '{p}' out of layer '{}' into '{dst}'", l.name); }
                }
            }
            if Path::new(&line.path).is_dir() {
                let (changes_by_layer, _) = self.status_fast_native_with_layers(&line, existing_layers)?;
                for (lname, items) in &changes_by_layer {
                    if lname == MAIN_LAYER { continue; }
                    for it in items {
                        let dst = new_router.layer_for_path(&it.path);
                        if dst != lname { bail!("refusing layer routing change that moves uncommitted path '{}' out of layer '{lname}' into '{dst}'", it.path); }
                    }
                }
            }
        }
        Ok(())
    }
}

fn resolve_decl_vis(raw: &str, existing: Option<&LayerVisibility>) -> Option<LayerVisibility> {
    if raw.trim().is_empty() { existing.cloned() } else { Some(LayerVisibility::from_str(raw)) }
}

fn glob_literal_prefix_owned(pat: &str) -> String {
    let norm = pat.trim_start_matches("./").trim_start_matches('/');
    let mut out = String::new();
    let mut chars = norm.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => if let Some(next) = chars.next() { out.push(next); } else { break; },
            '*' | '?' | '[' | '{' => break,
            _ => out.push(c),
        }
    }
    out
}

fn glob_literal_prefix(pat: &str) -> &str {
    let norm = pat.trim_start_matches("./").trim_start_matches('/');
    let meta = norm.find(['*', '?', '[', '{', '\\']).unwrap_or(norm.len());
    &norm[..meta]
}

fn glob_literal_suffix(pat: &str) -> &str {
    let norm = pat.trim_start_matches("./").trim_start_matches('/');
    match norm.rfind(['*', '?', '[', ']', '{', '}', '\\']) {
        Some(pos) => &norm[pos + 1..],
        None => norm,
    }
}

fn expand_top_braces(pat: &str) -> Option<Vec<String>> {
    let Some((pre, rest)) = pat.split_once('{') else { return Some(vec![pat.to_string()]); };
    let (inner, post) = rest.split_once('}')?;
    if [pre, inner, post].iter().any(|s| s.contains(['{', '[', '\\'])) { return None; }
    let alts: Vec<&str> = inner.split(',').collect();
    (!alts.is_empty() && alts.len() <= 16).then(|| alts.into_iter().map(|a| format!("{pre}{a}{post}")).collect())
}

fn globs_may_overlap_single(p_a: &str, p_b: &str) -> bool {
    let (pa, pb) = (glob_literal_prefix_owned(p_a), glob_literal_prefix_owned(p_b));
    if !pa.is_empty() && !pb.is_empty() && !pa.starts_with(&pb) && !pb.starts_with(&pa) {
        return false;
    }
    let (sa, sb) = (glob_literal_suffix(p_a), glob_literal_suffix(p_b));
    if !sa.is_empty() && !sb.is_empty() && !sa.ends_with(sb) && !sb.ends_with(sa) {
        return false;
    }
    let is_lit = |p: &str| !p.contains(['*', '?', '[', '{', '\\']);
    if is_lit(p_a) {
        let norm_a = p_a.trim_start_matches("./").trim_start_matches('/');
        return Glob::new(p_b).map(|g| g.compile_matcher().is_match(norm_a)).unwrap_or(true);
    }
    if is_lit(p_b) {
        let norm_b = p_b.trim_start_matches("./").trim_start_matches('/');
        return Glob::new(p_a).map(|g| g.compile_matcher().is_match(norm_b)).unwrap_or(true);
    }
    true
}

/// Sound over-approximation of whether two glob patterns could ever match a common path:
/// expands unescaped top-level brace groups (falling back conservatively on nested or >16-option
/// groups) and unescapes `\` prefixes, returning `false` only when provably disjoint.
pub(crate) fn globs_may_overlap(p_a: &str, p_b: &str) -> bool {
    match (expand_top_braces(p_a), expand_top_braces(p_b)) {
        (Some(as_), Some(bs_)) => as_.iter().any(|a| bs_.iter().any(|b| globs_may_overlap_single(a, b))),
        _ => globs_may_overlap_single(p_a, p_b),
    }
}
