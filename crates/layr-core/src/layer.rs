//! Stacked `Layer` path routing and key management (ADR-0003).

use crate::config::LocalPeerConfig;
use crate::model::{LayerRecord, LayerVisibility, now_unix};
use crate::repo::Repo;
use anyhow::{Result, anyhow, bail};
use globset::{Glob, GlobSet, GlobSetBuilder};
use layr_objects::{GitOid, LayerKey, ObjectId, Tree, unwrap_layer_key, wrap_layer_key};
use rusqlite::{OptionalExtension, params};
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

/// Single source of truth for validating non-`main` layer names (rejecting empty, `main`, `.`,
/// path separators, and `..`).
pub fn validate_non_main_layer_name(name: &str) -> Result<()> {
    if name.is_empty() || name == MAIN_LAYER || name == "." || name.contains(['/', '\\']) || name.contains("..") {
        bail!("invalid layer name '{name}'");
    }
    Ok(())
}

/// True iff `candidate` strictly widens `current` (every existing pattern is preserved and at
/// least one genuinely new pattern is added; equal-length reorders and duplicates are not widening).
pub fn strictly_widens_paths(candidate: &[String], current: &[String]) -> bool {
    candidate.iter().any(|p| !current.contains(p)) && current.iter().all(|p| candidate.contains(p))
}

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
        ordered.sort_by(|a, b| b.visibility.is_encrypted().cmp(&a.visibility.is_encrypted()).then_with(|| a.name.cmp(&b.name)));
        let mut rules = Vec::new();
        let mut raw_prefixes = Vec::new();
        for layer in ordered {
            let mut builder = GlobSetBuilder::new();
            for pat in &layer.paths {
                builder.add(Glob::new(pat)?);
                raw_prefixes.push(glob_literal_prefix(pat));
            }
            rules.push((layer.name.clone(), builder.build()?));
        }
        Ok(Self { rules, raw_prefixes })
    }

    pub fn layer_for_path(&self, rel_path: &str) -> &str {
        let norm = rel_path.trim_start_matches("./");
        for (name, set) in &self.rules {
            if set.is_match(norm) {
                return name.as_str();
            }
        }
        MAIN_LAYER
    }

    pub fn could_match_dir(&self, dir_rel: &str) -> bool {
        let d = format!("{}/", dir_rel.trim_start_matches("./").trim_matches('/'));
        self.raw_prefixes.iter().any(|lit| lit.is_empty() || d.starts_with(lit.as_str()) || lit.starts_with(&d))
    }
}

/// Unwrap all encrypted layer keys (`private` and `asset`) authorized for the local peer.
pub fn unlock_peer_layers(layers: &[LayerRecord], local_peer: &LocalPeerConfig) -> Result<BTreeMap<String, LayerKey>> {
    let my_sec = local_peer.box_secret_bytes()?;
    let mut keys = BTreeMap::new();
    for layer in layers.iter().filter(|l| l.visibility.is_encrypted()) {
        let Some(wrapped) = layer.wrapped_keys.iter().find(|w| w.peer_id == local_peer.id) else {
            continue;
        };
        let key = unwrap_layer_key(wrapped, &layer.name, &my_sec).map_err(|e| anyhow!("unlock layer '{}': {e}", layer.name))?;
        if wrapped.signer_peer_id.is_some() && layer.key_id.as_ref().is_some_and(|kid| key.key_id() != *kid) {
            continue;
        }
        keys.insert(layer.name.clone(), key);
    }
    Ok(keys)
}

impl Repo {
    /// Sign `wk` with the local peer's Ed25519 key over `(project, layer, kid, paths)`.
    pub fn sign_layer_wrap(
        &self,
        wk: &mut layr_objects::WrappedLayerKey,
        layer_name: &str,
        kid: &str,
        paths: &[String],
    ) -> Result<()> {
        let payload = wk.rotation_signature_payload(&self.project, layer_name, kid, paths);
        wk.signer_peer_id = Some(self.global_cfg.peer.id.clone());
        wk.signature_b64 = Some(self.global_cfg.peer.sign_bytes(payload.as_bytes())?);
        wk.signed_paths = Some(paths.to_vec());
        Ok(())
    }

    /// Wrap and sign the active encrypted layer key for `peer_id` (preserving current `key_epoch`).
    pub fn grant_layer_to_peer(&self, layer_name: &str, peer_id: &str, peer_box_pub: &[u8; 32]) -> Result<()> {
        let layers = self.list_layers()?;
        let mut layer =
            layers.iter().find(|l| l.name == layer_name).cloned().ok_or_else(|| anyhow!("layer '{layer_name}' not found"))?;
        if !layer.visibility.is_encrypted() {
            bail!("layer '{layer_name}' is not encrypted and does not need a key grant");
        }
        let keys = unlock_peer_layers(&layers, &self.global_cfg.peer)?;
        let key = keys.get(layer_name).ok_or_else(|| anyhow!("local peer does not hold key for layer '{layer_name}'"))?;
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
        tx: &rusqlite::Connection,
        layer_name: &str,
        new_paths: &[String],
    ) -> Result<()> {
        let row: Option<(Option<String>, String)> = tx
            .query_row("SELECT key_id, wrapped_keys_json FROM layers WHERE name = ?1", params![layer_name], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .optional()?;
        let Some((Some(kid), wk_json)) = row else {
            return Ok(());
        };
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
        validate_non_main_layer_name(layer_name)?;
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
        layr_objects::fsutil::write_file_atomic(
            &history_path,
            &serde_json::to_vec_pretty(&history)?,
            "keyhist",
            Some(0o600),
            false,
        )?;
        Ok((history_path, history.len()))
    }

    /// Load archived historical keys for `layer_name` from `<project>/keys/<layer>.history.json` (newest first).
    pub fn layer_key_history(&self, layer_name: &str) -> Vec<LayerKey> {
        if validate_non_main_layer_name(layer_name).is_err() {
            return Vec::new();
        }
        let Ok(raw) = fs::read_to_string(self.project_dir.join("keys").join(format!("{layer_name}.history.json"))) else {
            return Vec::new();
        };
        serde_json::from_str::<Vec<String>>(&raw)
            .unwrap_or_default()
            .into_iter()
            .rev()
            .filter_map(|s| LayerKey::from_base64(&s).ok())
            .collect()
    }

    /// Return all decryption keys per encrypted layer: active key first, then archived history keys newest-first.
    pub fn all_layer_keys(&self) -> Result<BTreeMap<String, Vec<LayerKey>>> {
        let active = self.layer_keys()?;
        let mut out = BTreeMap::new();
        for layer in self.list_layers()?.into_iter().filter(|l| l.visibility.is_encrypted()) {
            let ak = active.get(&layer.name);
            let ks: Vec<LayerKey> = ak
                .cloned()
                .into_iter()
                .chain(self.layer_key_history(&layer.name).into_iter().filter(|k| ak != Some(k)))
                .collect();
            if !ks.is_empty() {
                out.insert(layer.name, ks);
            }
        }
        Ok(out)
    }

    /// Decrypt an encrypted pool object trying `active_key` first, then lazily falling back to archived history keys.
    pub fn get_private_object_any_key(
        &self,
        layer_name: &str,
        kind: &str,
        oid: &ObjectId,
        active_key: Option<&LayerKey>,
    ) -> Result<Vec<u8>> {
        let mut last_err = None;
        let history = std::iter::once_with(|| self.layer_key_history(layer_name)).flatten().filter(|k| active_key != Some(k));
        for key in active_key.into_iter().cloned().chain(history) {
            match self.pool.get_private_object(&key, layer_name, kind, oid) {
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
    pub fn merge_wire_layer_tx(
        tx: &rusqlite::Transaction<'_>,
        layer: &LayerRecord,
        allow_key_update: bool,
        replace_all_keys: bool,
        allow_widen_paths: bool,
    ) -> Result<()> {
        if layer.name == MAIN_LAYER {
            if layer.visibility != LayerVisibility::Public {
                bail!("layer 'main' must be public");
            }
        } else {
            validate_non_main_layer_name(&layer.name)?;
        }
        let existing: Option<(String, Option<String>, String, String)> = tx
            .query_row(
                "SELECT visibility, key_id, wrapped_keys_json, paths_json FROM layers WHERE name = ?1",
                params![layer.name],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?;
        if let Some((ex_vis_s, ex_key_id, ex_wk_json, ex_paths_json)) = existing {
            if LayerVisibility::from_str(&ex_vis_s) != layer.visibility {
                bail!(
                    "cannot change existing layer '{}' visibility from '{ex_vis_s}' to '{}'",
                    layer.name,
                    layer.visibility.as_str()
                );
            }
            let same_kid = ex_key_id.is_some() && ex_key_id == layer.key_id;
            let merged_keys: Vec<layr_objects::WrappedLayerKey> = if allow_key_update
                && replace_all_keys
                && !layer.wrapped_keys.is_empty()
            {
                layer.wrapped_keys.clone()
            } else {
                let mut cur: Vec<layr_objects::WrappedLayerKey> = serde_json::from_str(&ex_wk_json).unwrap_or_default();
                for wk in &layer.wrapped_keys {
                    if allow_key_update {
                        cur.retain(|x| x.peer_id != wk.peer_id);
                        cur.push(wk.clone());
                    } else if let Some(pos) = cur.iter().position(|x| x.peer_id == wk.peer_id) {
                        let cur_wk = &cur[pos];
                        let wider_sig = match (&cur_wk.signed_paths, &wk.signed_paths) {
                            (Some(cp), Some(wp)) => strictly_widens_paths(wp, cp),
                            (None, Some(_)) => true,
                            _ => false,
                        };
                        if same_kid && wk.is_signed() && wk.key_epoch >= cur_wk.key_epoch && (!cur_wk.is_signed() || wider_sig) {
                            cur[pos] = wk.clone();
                        }
                    } else if same_kid || ex_key_id.is_none() || layer.key_id.is_none() {
                        let mut sanitized = wk.clone();
                        if !sanitized.is_signed() {
                            sanitized.key_epoch = 0;
                        }
                        cur.push(sanitized);
                    }
                }
                cur
            };
            let ex_paths: Vec<String> = serde_json::from_str(&ex_paths_json).unwrap_or_default();
            let paths = if (ex_paths.is_empty() || allow_widen_paths) && strictly_widens_paths(&layer.paths, &ex_paths) {
                &layer.paths
            } else {
                &ex_paths
            };
            let key_id = if allow_key_update {
                layer.key_id.as_ref().or(ex_key_id.as_ref())
            } else {
                ex_key_id.as_ref().or(layer.key_id.as_ref())
            };
            tx.execute(
                "UPDATE layers SET key_id = ?1, wrapped_keys_json = ?2, paths_json = ?3 WHERE name = ?4",
                params![key_id, serde_json::to_string(&merged_keys)?, serde_json::to_string(paths)?, layer.name],
            )?;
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
        if layer_name == MAIN_LAYER || self.layer_uses_git_objects(layer_name) {
            return true;
        }
        self.get_commit(oid).ok().flatten().is_some_and(|c| self.read_commit_files(&c).is_ok())
    }

    pub(crate) fn overlay_config_layers(&self, db_layers: &[LayerRecord], cfg: &crate::config::RepoConfig) -> Vec<LayerRecord> {
        let mut layers = db_layers.to_vec();
        for (name, decl) in &cfg.layers {
            if name == MAIN_LAYER || decl.paths.is_empty() {
                continue;
            }
            let ex_vis = layers.iter().find(|l| l.name == *name).map(|l| l.visibility.clone());
            let Some(vis) = resolve_decl_vis(&decl.visibility, ex_vis.as_ref()) else {
                continue;
            };
            // Only skip a non-encrypted declaration that would shadow an existing DB encrypted layer;
            // encrypted declarations are never dropped so private files can never fall through to `main`.
            if !vis.is_encrypted()
                && db_layers.iter().any(|o| {
                    o.visibility.is_encrypted()
                        && o.name != *name
                        && decl.paths.iter().any(|p| o.paths.iter().any(|op| globs_may_overlap(p, op)))
                })
            {
                continue;
            }
            if let Some(ex) = layers.iter_mut().find(|l| l.name == *name) {
                match (ex.visibility.is_encrypted(), vis.is_encrypted()) {
                    (true, true) => {
                        for p in &decl.paths {
                            if !ex.paths.contains(p) {
                                ex.paths.push(p.clone());
                            }
                        }
                    }
                    (false, true) => {
                        *ex = LayerRecord {
                            name: name.clone(),
                            visibility: vis,
                            key_id: None,
                            wrapped_keys: Vec::new(),
                            paths: decl.paths.clone(),
                            remote_url: None,
                            created_at: 0,
                        }
                    }
                    (false, false) if ex.visibility == vis => ex.paths = decl.paths.clone(),
                    _ => {}
                }
            } else {
                layers.push(LayerRecord {
                    name: name.clone(),
                    visibility: vis,
                    key_id: None,
                    wrapped_keys: Vec::new(),
                    paths: decl.paths.clone(),
                    remote_url: None,
                    created_at: 0,
                });
            }
        }
        layers
    }

    /// Resolve initial layer heads for a new workspace (shared by native `line_new` and live FUSE):
    /// attaches `main_oid` plus all latest readable upper layers, excluding encrypted layers only when `!include_private`.
    pub fn resolve_initial_layer_heads(
        &self,
        main_oid: Option<String>,
        include_private: bool,
    ) -> Result<std::collections::BTreeMap<String, String>> {
        let mut layer_heads = std::collections::BTreeMap::new();
        if let Some(oid) = main_oid {
            layer_heads.insert(MAIN_LAYER.to_string(), oid);
        }
        let keys = self.layer_keys()?;
        for layer in self.list_layers()? {
            if layer.name == MAIN_LAYER {
                continue;
            }
            if layer.visibility.is_encrypted() && (!include_private || !keys.contains_key(&layer.name)) {
                continue;
            }
            if let Some(r) = self.get_ref(&layer.name, &format!("refs/layers/{}/heads/main", layer.name))?
                && self.is_layer_head_readable(&layer.name, &r.target_oid)
            {
                layer_heads.insert(layer.name, r.target_oid);
            }
        }
        Ok(layer_heads)
    }

    fn resolve_committed_layr_toml(&self, root_tree: &GitOid, commit_oid: &str) -> Result<CommittedToml> {
        let mut tree_stack = vec![*root_tree];
        let mut remaining = std::collections::VecDeque::from(["layr.toml".to_string()]);
        let mut hops = 0..8usize;
        let mut followed_link = false;
        while let Some(comp) = remaining.pop_front() {
            if comp == "." {
                continue;
            }
            if comp == ".." {
                if tree_stack.len() <= 1 {
                    return Ok(CommittedToml::Absent);
                }
                tree_stack.pop();
                continue;
            }
            let cur_tree = *tree_stack.last().expect("root tree");
            let (kind, raw) = self.pool.get_git_object(&cur_tree)?;
            if kind != layr_objects::GitObjKind::Tree {
                bail!("expected git tree at {}, got {kind:?}", cur_tree.to_hex());
            }
            let Some((oid, mode)) = layr_objects::find_git_tree_entry(&raw, &comp)? else {
                return Ok(if !followed_link {
                    CommittedToml::Absent
                } else {
                    CommittedToml::Malformed(format!(
                        "dangling committed layr.toml symlink component '{comp}' at {}",
                        crate::short_oid(commit_oid)
                    ))
                });
            };
            if mode == 0o120000 {
                followed_link = true;
                if hops.next().is_none() {
                    return Ok(CommittedToml::Malformed(format!(
                        "committed layr.toml symlink loop at {}",
                        crate::short_oid(commit_oid)
                    )));
                }
                let (bkind, link_bytes) = self.pool.get_git_object(&oid)?;
                if bkind != layr_objects::GitObjKind::Blob {
                    bail!("expected git blob for layr.toml symlink at {}", crate::short_oid(commit_oid));
                }
                let Ok(target) = std::str::from_utf8(&link_bytes) else {
                    return Ok(CommittedToml::Malformed(format!(
                        "committed layr.toml symlink at {} is not valid UTF-8",
                        crate::short_oid(commit_oid)
                    )));
                };
                if target.starts_with('/') || target.is_empty() {
                    return Ok(CommittedToml::Absent);
                }
                if target.ends_with('/') {
                    remaining.push_front(".".to_string());
                }
                for part in target.split('/').rev() {
                    if !part.is_empty() {
                        remaining.push_front(part.to_string());
                    }
                }
                continue;
            }
            if remaining.is_empty() {
                return Ok(if mode == 0o040000 || mode == 0o160000 { CommittedToml::Absent } else { CommittedToml::Blob(oid) });
            }
            if mode == 0o040000 {
                tree_stack.push(oid);
            } else {
                return Ok(CommittedToml::Malformed(format!(
                    "non-directory committed layr.toml symlink component '{comp}' at {}",
                    crate::short_oid(commit_oid)
                )));
            }
        }
        Ok(CommittedToml::Absent)
    }

    /// Load ONLY tracked `layr.toml` inside `commit_oid` (no project-local merge). Missing Git objects
    /// / DB errors always propagate; `tolerate_parse_err` returns `Ok(None)` on malformed committed TOML.
    pub(crate) fn load_committed_tracked_config_opt(
        &self,
        conn: &rusqlite::Connection,
        commit_oid: &str,
        tolerate_parse_err: bool,
    ) -> Result<Option<crate::config::RepoConfig>> {
        let tree_oid = match conn
            .query_row("SELECT tree_id FROM commits WHERE oid = ?1", params![commit_oid], |r| r.get::<_, String>(0))
            .optional()?
        {
            Some(tid) => GitOid::from_hex(&tid)?,
            None => match self.pool.get_git_object(&GitOid::from_hex(commit_oid)?) {
                Ok((layr_objects::GitObjKind::Commit, raw)) => layr_objects::decode_git_commit(&raw)?.tree,
                _ => bail!("commit '{}' not found while loading layr.toml", crate::short_oid(commit_oid)),
            },
        };
        let blob_oid = match self.resolve_committed_layr_toml(&tree_oid, commit_oid)? {
            CommittedToml::Absent => return Ok(Some(crate::config::RepoConfig::default())),
            CommittedToml::Malformed(_) if tolerate_parse_err => return Ok(None),
            CommittedToml::Malformed(msg) => bail!("{msg}"),
            CommittedToml::Blob(oid) => oid,
        };
        let (bkind, bytes) = self.pool.get_git_object(&blob_oid)?;
        if bkind != layr_objects::GitObjKind::Blob {
            bail!("expected git blob for layr.toml at {}", crate::short_oid(commit_oid));
        }
        let parsed = std::str::from_utf8(&bytes)
            .map_err(|e| anyhow!("layr.toml at {} is not valid UTF-8: {e}", crate::short_oid(commit_oid)))
            .and_then(|s| {
                crate::config::RepoConfig::parse(s)
                    .map_err(|e| anyhow!("parse layr.toml at {}: {e}", crate::short_oid(commit_oid)))
            });
        match parsed {
            Ok(c) => Ok(Some(c)),
            Err(_) if tolerate_parse_err => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Authoritative committed layers at `commit_oid` (defaulting to `refs/heads/main`):
    /// DB layers overlaid with committed `layr.toml` + project-local config. Missing Git objects and
    /// DB errors ALWAYS propagate; when `tolerate_parse_err` is true, malformed TOML in an
    /// already-committed `layr.toml` falls back to DB + local config so `status`/`snap -m fix` can recover.
    pub(crate) fn committed_layers_at_mode(
        &self,
        commit_oid: Option<&str>,
        tolerate_parse_err: bool,
    ) -> Result<Vec<LayerRecord>> {
        self.db.read(|conn| self.committed_layers_at_mode_conn(conn, commit_oid, tolerate_parse_err))
    }

    pub(crate) fn committed_layers_at_mode_conn(
        &self,
        conn: &rusqlite::Connection,
        commit_oid: Option<&str>,
        tolerate_parse_err: bool,
    ) -> Result<Vec<LayerRecord>> {
        let db_layers = Self::list_layers_conn(conn)?;
        let oid = match commit_oid {
            Some(o) => Some(o.to_string()),
            None => conn
                .query_row("SELECT target_oid FROM refs WHERE layer = 'main' AND name = 'refs/heads/main'", [], |r| {
                    r.get::<_, String>(0)
                })
                .optional()?,
        };
        let mut cfg = match oid {
            Some(ref o) => {
                let is_lazy: bool = conn
                    .query_row("SELECT mount_kind = 'lazy' FROM lines WHERE name = 'main'", [], |r| r.get(0))
                    .optional()?
                    .unwrap_or(false);
                if is_lazy && GitOid::from_hex(o).ok().is_some_and(|go| !self.pool.has_git(&go)) {
                    return Ok(db_layers);
                }
                self.load_committed_tracked_config_opt(conn, o, tolerate_parse_err)?.unwrap_or_default()
            }
            None => crate::config::RepoConfig::default(),
        };
        self.merge_project_local_config(&mut cfg)?;
        Ok(self.overlay_config_layers(&db_layers, &cfg))
    }

    /// Find the committed `main`-layer HEAD for workspace `root` (canonicalizing for macOS `/var`).
    fn line_head_for_root(&self, root: &Path) -> Result<Option<String>> {
        let r_canon = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        Ok(self
            .list_lines()?
            .into_iter()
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
                        for p in l.paths {
                            if !ex.paths.contains(&p) {
                                ex.paths.push(p);
                            }
                        }
                    }
                    (false, true) => {
                        *ex = l;
                    }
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
            if tname == MAIN_LAYER || tdecl.paths.is_empty() {
                continue;
            }
            let ex_vis = fallback_vis.iter().find(|l| l.name == *tname).map(|l| l.visibility.clone());
            let Some(tvis) = resolve_decl_vis(&tdecl.visibility, ex_vis.as_ref()) else {
                continue;
            };
            if !tvis.is_encrypted() {
                continue;
            }
            let Some(wdecl) = new_cfg.layers.get(tname) else {
                bail!("refusing layer routing change that removes encrypted layer '{tname}' from tracked layr.toml");
            };
            if let Some(wvis) = resolve_decl_vis(&wdecl.visibility, Some(&tvis))
                && wvis != tvis
            {
                bail!(
                    "cannot change existing layer '{tname}' visibility from '{}' to '{}' without migrating history",
                    tvis.as_str(),
                    wvis.as_str()
                );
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
    pub fn effective_layers_for_line(&self, root: &Path) -> Result<Vec<LayerRecord>> {
        let head = self.line_head_for_root(root)?;
        self.effective_layers_with_head(root, head.as_deref(), false)
    }

    /// Authoritative effective layers for an in-flight (possibly unregistered) `LineRecord`.
    /// Includes the line's explicit `main` commit head even before the line is inserted into SQLite,
    /// and fails closed if a workspace or project `layr.toml` exists but cannot be parsed.
    pub(crate) fn effective_layers_for_record(&self, line: &crate::model::LineRecord) -> Result<Vec<LayerRecord>> {
        self.effective_layers_with_head(Path::new(&line.path), line.layer_heads.get(MAIN_LAYER).map(String::as_str), true)
    }

    pub fn effective_layers_with_head(&self, root: &Path, line_head: Option<&str>, strict_cfg: bool) -> Result<Vec<LayerRecord>> {
        let mut base = self.committed_layers_at_mode(None, !strict_cfg)?;
        if let Some(lh) = line_head {
            Self::union_encrypted_layers(&mut base, self.committed_layers_at_mode(Some(lh), !strict_cfg)?);
        }
        if strict_cfg {
            for dir in [root, self.project_dir.as_path()] {
                let p = dir.join("layr.toml");
                if layr_objects::fsutil::lstat_opt(&p).map_err(|e| anyhow!("read layr.toml at {}: {e}", p.display()))?.is_some()
                    && !fs::metadata(&p).map_err(|e| anyhow!("read layr.toml at {}: {e}", p.display()))?.is_file()
                {
                    bail!("unreadable layr.toml at {}", p.display());
                }
            }
        }
        match self.load_effective_config(Some(root)) {
            Ok(cfg) => Ok(self.overlay_config_layers(&base, &cfg)),
            Err(e) if strict_cfg => Err(e),
            Err(_) => Ok(base),
        }
    }

    /// Guard merge/land/rebase/queue/sync transitions against incoming `main` commits (including
    /// intermediate branch history!) that contain paths owned by an encrypted layer or narrow/drop
    /// an effective encrypted declaration. Always derives baseline from committed `old_main_head`.
    pub fn verify_main_commit_routing_safe(&self, old_main_head: Option<&str>, candidate_main_oid: &str) -> Result<()> {
        self.db.read(|conn| self.verify_main_commit_routing_safe_conn(conn, old_main_head, candidate_main_oid))
    }

    pub fn verify_main_commit_routing_safe_conn(
        &self,
        conn: &rusqlite::Connection,
        old_main_head: Option<&str>,
        candidate_main_oid: &str,
    ) -> Result<()> {
        self.verify_main_commit_routing_inner(conn, old_main_head, candidate_main_oid, false, false).map(|_| ())
    }

    pub fn verify_main_commit_routing_and_sync_tx(
        &self,
        tx: &rusqlite::Connection,
        old_main_head: Option<&str>,
        candidate_main_oid: &str,
        sync_global: bool,
        insert_new_git: bool,
    ) -> Result<()> {
        let ops = self.verify_main_commit_routing_inner(tx, old_main_head, candidate_main_oid, sync_global, insert_new_git)?;
        self.apply_prepared_layer_sync_tx(tx, &ops)
    }

    pub(crate) fn verify_main_commit_routing_with_sync_ops(
        &self,
        old_main_head: Option<&str>,
        candidate_main_oid: &str,
        sync_global: bool,
    ) -> Result<Vec<LayerSyncOp>> {
        self.db
            .read(|conn| self.verify_main_commit_routing_inner(conn, old_main_head, candidate_main_oid, sync_global, sync_global))
    }

    fn verify_main_commit_routing_inner(
        &self,
        conn: &rusqlite::Connection,
        old_main_head: Option<&str>,
        candidate_main_oid: &str,
        sync_global: bool,
        insert_new_git: bool,
    ) -> Result<Vec<LayerSyncOp>> {
        let old_layers = self.committed_layers_at_mode_conn(conn, old_main_head, true)?;
        let old_router = LayerRouter::from_layers(&old_layers)?;
        let enc_names: std::collections::HashSet<&str> =
            old_layers.iter().filter(|l| l.visibility.is_encrypted()).map(|l| l.name.as_str()).collect();
        if !enc_names.is_empty() {
            let main_ref_oid: Option<String> = conn
                .query_row("SELECT target_oid FROM refs WHERE layer = 'main' AND name = 'refs/heads/main'", [], |r| r.get(0))
                .optional()?;
            let mut old_anc = std::collections::HashSet::new();
            for seed in [old_main_head, main_ref_oid.as_deref()].into_iter().flatten() {
                if !old_anc.contains(seed) {
                    old_anc.extend(Repo::ancestors_of_conn(conn, seed)?);
                }
            }
            let (mut seen, mut seen_trees, mut q) = (
                std::collections::HashSet::new(),
                std::collections::HashSet::new(),
                std::collections::VecDeque::from([candidate_main_oid.to_string()]),
            );
            while let Some(cur) = q.pop_front() {
                if old_anc.contains(&cur) || !seen.insert(cur.clone()) {
                    continue;
                }
                let (layr_objects::GitObjKind::Commit, raw) = self.pool.get_git_object(&GitOid::from_hex(&cur)?)? else {
                    continue;
                };
                let gc = layr_objects::decode_git_commit(&raw)?;
                if seen_trees.insert(gc.tree) {
                    for p in self.read_git_tree_entries(&gc.tree)?.into_keys() {
                        let owner = old_router.layer_for_path(&p);
                        if enc_names.contains(owner) {
                            bail!(
                                "refusing merge: incoming public commit '{}' contains path '{p}' owned by encrypted layer '{owner}'",
                                crate::short_oid(&cur)
                            );
                        }
                    }
                }
                q.extend(gc.parents.into_iter().map(|p| p.to_hex()));
            }
        }
        let new_layers = self.committed_layers_at_mode_conn(conn, Some(candidate_main_oid), false)?;
        let old_tracked = old_main_head.map(|oid| self.load_committed_tracked_config_opt(conn, oid, true)).transpose()?.flatten();
        let new_tracked = self.load_committed_tracked_config_opt(conn, candidate_main_oid, false)?;
        if let (Some(oc), Some(nc)) = (&old_tracked, &new_tracked) {
            Self::verify_tracked_encrypted_declarations_preserved(oc, nc, &old_layers)?;
        }
        fn routing_key(l: &LayerRecord) -> (&str, &LayerVisibility, &[String]) {
            (&l.name, &l.visibility, &l.paths)
        }
        let changed = !new_layers.iter().map(routing_key).eq(old_layers.iter().map(routing_key));
        if changed {
            self.verify_layer_routing_preserved(&old_layers, &new_layers)?;
        }
        if !sync_global || (!changed && new_layers.len() <= 1) {
            return Ok(Vec::new());
        }
        let (db_layers, local_cfg) = (Self::list_layers_conn(conn)?, self.load_project_local_config()?);
        Ok(new_layers
            .into_iter()
            .filter(|nl| nl.name != MAIN_LAYER)
            .filter_map(|nl| {
                let db_l = db_layers.iter().find(|l| l.name == nl.name);
                if nl.visibility == LayerVisibility::Git {
                    let local_remote = local_cfg.layers.get(&nl.name).and_then(|d| d.remote.clone());
                    let should_sync = match db_l {
                        Some(d) => d.paths != nl.paths || (local_remote.is_some() && d.remote_url != local_remote),
                        None => insert_new_git,
                    };
                    should_sync.then(|| LayerSyncOp::UpsertGit {
                        name: nl.name,
                        paths: nl.paths,
                        insert_remote: local_remote.clone(),
                        local_remote,
                    })
                } else if nl.visibility.is_encrypted() && db_l.is_some_and(|d| !nl.paths.iter().all(|p| d.paths.contains(p))) {
                    Some(LayerSyncOp::UpdateEncryptedPaths { name: nl.name, vis: nl.visibility, paths: nl.paths })
                } else {
                    None
                }
            })
            .collect())
    }

    /// Validate `layr.toml` layer declarations without mutating SQLite; apply the returned ops
    /// inside an atomic transaction via `apply_prepared_layer_sync_tx`.
    /// Encrypted layer paths are strictly additive across all config sources (no narrowing).
    pub(crate) fn prepare_declared_layers_sync(
        &self,
        line_path: Option<&Path>,
        allow_committed_new_remote: bool,
    ) -> Result<Vec<LayerSyncOp>> {
        let cfg = self.load_effective_config(line_path)?;
        let local_cfg = self.load_project_local_config()?;
        let db_layers = self.list_layers()?;
        let mut existing_layers = self.committed_layers_at_mode(None, true)?;
        let line_head = match line_path {
            Some(lp) => self.line_head_for_root(lp)?,
            None => None,
        };
        let tracked_committed = match line_head.as_deref() {
            Some(oid) => self.db.read(|conn| self.load_committed_tracked_config_opt(conn, oid, true))?,
            None => None,
        };
        let tracked_working = line_path.map(crate::config::RepoConfig::load).transpose()?.unwrap_or_default();
        if let Some(ref tc) = tracked_committed {
            Self::union_encrypted_layers(&mut existing_layers, self.overlay_config_layers(&db_layers, tc));
            Self::verify_tracked_encrypted_declarations_preserved(tc, &tracked_working, &existing_layers)?;
        }
        let mut candidate = existing_layers.clone();
        let mut routing_changed = false;
        let mut ops = Vec::new();
        for (name, decl) in &cfg.layers {
            if name == MAIN_LAYER {
                continue;
            }
            validate_non_main_layer_name(name)?;
            let local_remote = local_cfg.layers.get(name).and_then(|d| d.remote.clone());
            let insert_remote = if allow_committed_new_remote {
                local_remote.clone().or_else(|| decl.remote.clone())
            } else {
                local_remote.clone()
            };
            let in_db = db_layers.iter().any(|l| l.name == *name);
            if let Some(ex) = candidate.iter_mut().find(|l| l.name == *name) {
                let vis = resolve_decl_vis(&decl.visibility, Some(&ex.visibility)).unwrap();
                if ex.visibility != vis {
                    bail!(
                        "cannot change existing layer '{name}' visibility from '{}' to '{}' without migrating history",
                        ex.visibility.as_str(),
                        vis.as_str()
                    );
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
                if vis == LayerVisibility::Git
                    && (paths_updated || !in_db || (local_remote.is_some() && ex.remote_url != local_remote))
                {
                    ops.push(LayerSyncOp::UpsertGit { name: name.clone(), paths: ex.paths.clone(), insert_remote, local_remote });
                } else if vis.is_encrypted() && in_db && paths_updated {
                    ops.push(LayerSyncOp::UpdateEncryptedPaths { name: name.clone(), vis, paths: ex.paths.clone() });
                }
            } else if let Some(vis) = resolve_decl_vis(&decl.visibility, None)
                && (vis == LayerVisibility::Git || !decl.paths.is_empty())
            {
                let rem = (vis == LayerVisibility::Git).then(|| decl.remote.clone()).flatten();
                candidate.push(LayerRecord {
                    name: name.clone(),
                    visibility: vis.clone(),
                    key_id: None,
                    wrapped_keys: Vec::new(),
                    paths: decl.paths.clone(),
                    remote_url: rem,
                    created_at: 0,
                });
                routing_changed = true;
                if vis == LayerVisibility::Git {
                    ops.push(LayerSyncOp::UpsertGit {
                        name: name.clone(),
                        paths: decl.paths.clone(),
                        insert_remote,
                        local_remote,
                    });
                }
            }
        }
        if routing_changed {
            self.verify_layer_routing_preserved(&existing_layers, &candidate)?;
        }
        Ok(ops)
    }

    pub(crate) fn apply_prepared_layer_sync_tx(&self, tx: &rusqlite::Connection, ops: &[LayerSyncOp]) -> Result<()> {
        if ops.is_empty() {
            return Ok(());
        }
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
                    let Some(cur_json): Option<String> = tx
                        .query_row(
                            "SELECT paths_json FROM layers WHERE name = ?1 AND visibility = ?2",
                            params![name, vis.as_str()],
                            |r| r.get(0),
                        )
                        .optional()?
                    else {
                        continue;
                    };
                    let mut merged: Vec<String> = serde_json::from_str(&cur_json).unwrap_or_default();
                    let orig_len = merged.len();
                    for p in paths {
                        if !merged.contains(p) {
                            merged.push(p.clone());
                        }
                    }
                    if merged.len() > orig_len {
                        tx.execute(
                            "UPDATE layers SET paths_json = ?1 WHERE name = ?2 AND visibility = ?3",
                            params![serde_json::to_string(&merged)?, name, vis.as_str()],
                        )?;
                        self.resign_local_wrapped_keys_tx(tx, name, &merged)?;
                    }
                }
            }
        }
        Ok(())
    }

    pub(crate) fn parse_op_layer_paths(s: &str) -> BTreeMap<String, Vec<String>> {
        serde_json::from_str::<serde_json::Value>(s)
            .ok()
            .and_then(|v| serde_json::from_value(v.get("layer_paths")?.clone()).ok())
            .unwrap_or_default()
    }

    /// Pre-flight check for `undo`: refuse if any active line holds uncommitted files (not
    /// byte-identical to its restored public head) that would leave an encrypted layer under either
    /// restored global `layers.paths_json` or a restored line's committed `layr.toml`, and return
    /// the post-undo global `LayerRouter` when `layers.paths_json` changes.
    pub(crate) fn preflight_undo_layer_paths(
        &self,
        cur_lines: &[crate::model::LineRecord],
        pre_lines: &[crate::model::LineRecord],
        before_json: &str,
        after_json: &str,
    ) -> Result<Option<LayerRouter>> {
        let check_line = |l: &crate::model::LineRecord,
                          shrunk: &std::collections::HashSet<String>,
                          router: &LayerRouter|
         -> Result<()> {
            let (changes, _) = self.workspace_changes_readonly(l)?;
            let mut target_main = None;
            for (lname, files) in changes.into_iter().filter(|(n, _)| shrunk.contains(n)) {
                for f in files
                    .into_iter()
                    .filter(|f| f.kind != crate::model::FileChangeKind::Deleted && router.layer_for_path(&f.path) != lname)
                {
                    let entries = match &target_main {
                        Some(m) => m,
                        None => {
                            let oid = pre_lines
                                .iter()
                                .find(|p| p.name == l.name)
                                .unwrap_or(l)
                                .layer_heads
                                .get(MAIN_LAYER)
                                .map(String::as_str);
                            target_main.insert(oid.map(|o| self.read_commit_git_entries(o)).transpose()?.unwrap_or_default())
                        }
                    };
                    if !entries
                        .get(&f.path)
                        .is_some_and(|leaf| Self::disk_matches_tree_leaf(&Path::new(&l.path).join(&f.path), leaf))
                    {
                        bail!(
                            "refused undo: uncommitted file '{}' in line '{}' would leave encrypted layer '{lname}'; commit, stash, or remove it first",
                            f.path,
                            l.name
                        );
                    }
                }
            }
            Ok(())
        };
        let (before_lp, after_lp) = (Self::parse_op_layer_paths(before_json), Self::parse_op_layer_paths(after_json));
        let mut post_router = None;
        if before_lp != after_lp {
            let mut post_layers: Vec<LayerRecord> = self
                .list_layers()?
                .into_iter()
                .filter(|l| {
                    !(l.visibility == LayerVisibility::Git && after_lp.contains_key(&l.name) && !before_lp.contains_key(&l.name))
                })
                .collect();
            let mut shrunk_enc = std::collections::HashSet::new();
            for l in &mut post_layers {
                if let Some(old_p) = before_lp.get(&l.name)
                    && after_lp.get(&l.name) != Some(old_p)
                {
                    if l.visibility.is_encrypted() && !l.paths.iter().all(|p| old_p.contains(p)) {
                        shrunk_enc.insert(l.name.clone());
                    }
                    l.paths = old_p.clone();
                }
            }
            let r = LayerRouter::from_layers(&post_layers)?;
            if !shrunk_enc.is_empty() {
                for l in cur_lines {
                    check_line(l, &shrunk_enc, &r)?;
                }
            }
            post_router = Some(r);
        }
        // Also guard per-line committed `layr.toml` encrypted narrowing on feature lines.
        for l in cur_lines {
            let cur_m = l.layer_heads.get(MAIN_LAYER).map(String::as_str);
            let pre_m =
                pre_lines.iter().find(|p| p.name == l.name).and_then(|p| p.layer_heads.get(MAIN_LAYER).map(String::as_str));
            if cur_m == pre_m {
                continue;
            }
            let cur_ls = self.committed_layers_at_mode(cur_m, true)?;
            if !cur_ls.iter().any(|x| x.visibility.is_encrypted()) {
                continue;
            }
            let pre_ls = self.committed_layers_at_mode(pre_m, true)?;
            let shrunk: std::collections::HashSet<String> = cur_ls
                .iter()
                .filter(|c| {
                    c.visibility.is_encrypted()
                        && !pre_ls.iter().find(|p| p.name == c.name).is_some_and(|p| c.paths.iter().all(|x| p.paths.contains(x)))
                })
                .map(|c| c.name.clone())
                .collect();
            if !shrunk.is_empty() {
                check_line(l, &shrunk, &LayerRouter::from_layers(&pre_ls)?)?;
            }
        }
        Ok(post_router)
    }

    pub(crate) fn restore_undo_layer_paths_tx(
        &self,
        tx: &rusqlite::Connection,
        op_id: &str,
        before_json: &str,
        after_json: &str,
    ) -> Result<()> {
        let (before_lp, after_lp) = (Self::parse_op_layer_paths(before_json), Self::parse_op_layer_paths(after_json));
        if before_lp == after_lp {
            return Ok(());
        }
        let read_cur = |lname: &str| -> Result<Option<(String, Vec<String>)>> {
            Ok(tx
                .query_row("SELECT visibility, paths_json FROM layers WHERE name = ?1", params![lname], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                })
                .optional()?
                .map(|(v, pj)| (v, serde_json::from_str(&pj).unwrap_or_default())))
        };
        for (lname, old_p) in &before_lp {
            let Some(exp_after) = after_lp.get(lname).filter(|e| *e != old_p) else {
                continue;
            };
            let Some((vis, cur_p)) = read_cur(lname)? else {
                bail!("refused undo: layer '{lname}' disappeared since op '{op_id}'");
            };
            if &cur_p != exp_after {
                bail!("refused undo: layer '{lname}' routing diverged since op '{op_id}'");
            }
            tx.execute("UPDATE layers SET paths_json = ?1 WHERE name = ?2", params![serde_json::to_string(old_p)?, lname])?;
            if matches!(vis.as_str(), "private" | "asset") {
                self.resign_local_wrapped_keys_tx(tx, lname, old_p)?;
            }
        }
        for (lname, exp_after) in after_lp.iter().filter(|(n, _)| !before_lp.contains_key(*n)) {
            let Some((vis, cur_p)) = read_cur(lname)? else {
                continue;
            };
            if vis != "git" {
                continue;
            }
            if &cur_p != exp_after {
                bail!("refused undo: layer '{lname}' diverged since op '{op_id}'");
            }
            tx.execute("DELETE FROM layers WHERE name = ?1 AND visibility = 'git'", params![lname])?;
        }
        Ok(())
    }

    pub fn sync_declared_layers_with_remote_trust(
        &self,
        line_path: Option<&Path>,
        allow_committed_new_remote: bool,
    ) -> Result<Vec<LayerRecord>> {
        let ops = self.prepare_declared_layers_sync(line_path, allow_committed_new_remote)?;
        if !ops.is_empty() {
            self.db.write(|tx| self.apply_prepared_layer_sync_tx(tx, &ops))?;
        }
        Ok(self.list_layers()?.into_iter().filter(|l| l.visibility == LayerVisibility::Git).collect())
    }

    /// Zero-leak routing guard shared by config sync and wire/pairing layer merges:
    /// refuses any layer table change that removes/narrows an encrypted layer, re-routes tracked or
    /// uncommitted files, or introduces a higher-priority overlapping pattern.
    pub fn verify_layer_routing_preserved(
        &self,
        existing_layers: &[LayerRecord],
        candidate_layers: &[LayerRecord],
    ) -> Result<()> {
        let new_router = LayerRouter::from_layers(candidate_layers)?;
        for ex in existing_layers {
            if !ex.visibility.is_encrypted() {
                continue;
            }
            let Some(cl) = candidate_layers.iter().find(|c| c.name == ex.name) else {
                bail!("refusing layer routing change that removes encrypted layer '{}'", ex.name);
            };
            if cl.visibility != ex.visibility {
                bail!(
                    "cannot change existing layer '{}' visibility from '{}' to '{}' without migrating history",
                    ex.name,
                    ex.visibility.as_str(),
                    cl.visibility.as_str()
                );
            }
            if !ex.paths.iter().all(|p| cl.paths.contains(p)) {
                bail!("refusing layer routing change that narrows encrypted layer '{}' patterns", ex.name);
            }
        }
        for cl in candidate_layers {
            if cl.name == MAIN_LAYER || cl.paths.is_empty() {
                continue;
            }
            let paths_changed = existing_layers.iter().find(|e| e.name == cl.name).is_none_or(|e| e.paths != cl.paths);
            if !paths_changed {
                continue;
            }
            for other in candidate_layers {
                if other.name == MAIN_LAYER || other.name == cl.name || other.paths.is_empty() {
                    continue;
                }
                let must_check = cl.visibility.is_encrypted()
                    || other.visibility.is_encrypted()
                    || (cl.name < other.name && existing_layers.iter().any(|e| e.name == other.name));
                if must_check {
                    for p_cl in &cl.paths {
                        for p_other in &other.paths {
                            if globs_may_overlap(p_cl, p_other) {
                                bail!(
                                    "refusing layer '{}' pattern '{p_cl}' whose pattern overlaps layer '{}' pattern '{p_other}'",
                                    cl.name,
                                    other.name
                                );
                            }
                        }
                    }
                }
            }
        }
        let keys = self.layer_keys()?;
        for line in self.list_lines_with_archived()? {
            for l in existing_layers {
                if l.name == MAIN_LAYER {
                    continue;
                }
                let Some(oid) = line.layer_heads.get(&l.name) else {
                    continue;
                };
                let Some(c) = self.get_commit(oid)? else {
                    continue;
                };
                let paths: Vec<String> = if l.visibility.is_git_backed() || c.tree_id.len() == 40 {
                    self.read_git_tree_entries(&GitOid::from_hex(&c.tree_id)?)?.into_keys().collect()
                } else {
                    let tid = ObjectId::from_hex(&c.tree_id)?;
                    let raw = self.get_private_object_any_key(&l.name, "tree", &tid, keys.get(&l.name)).map_err(|_| {
                        anyhow!("cannot verify layer routing change without key for encrypted layer '{}'", l.name)
                    })?;
                    Tree::decode(&raw)?.entries.into_keys().collect()
                };
                for p in paths {
                    let dst = new_router.layer_for_path(&p);
                    if dst != l.name {
                        bail!(
                            "refusing layer routing change that moves tracked path '{p}' out of layer '{}' into '{dst}'",
                            l.name
                        );
                    }
                }
            }
            if Path::new(&line.path).is_dir() {
                let changes_by_layer = self.scan_layers(&line, existing_layers)?.changes;
                for (lname, items) in &changes_by_layer {
                    if lname == MAIN_LAYER {
                        continue;
                    }
                    for it in items {
                        let dst = new_router.layer_for_path(&it.path);
                        if dst != lname {
                            bail!(
                                "refusing layer routing change that moves uncommitted path '{}' out of layer '{lname}' into '{dst}'",
                                it.path
                            );
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

enum CommittedToml {
    Absent,
    Malformed(String),
    Blob(GitOid),
}

fn resolve_decl_vis(raw: &str, existing: Option<&LayerVisibility>) -> Option<LayerVisibility> {
    if raw.trim().is_empty() { existing.cloned() } else { Some(LayerVisibility::from_str(raw)) }
}

fn glob_literal_prefix(pat: &str) -> String {
    let norm = pat.trim_start_matches("./").trim_start_matches('/');
    let mut out = String::new();
    let mut chars = norm.chars();
    while let Some(c) = chars.next() {
        match c {
            #[cfg(unix)]
            '\\' => {
                if let Some(next) = chars.next() {
                    out.push(next);
                } else {
                    break;
                }
            }
            '*' | '?' | '[' | '{' => break,
            _ => out.push(c),
        }
    }
    out
}

fn glob_literal_suffix(pat: &str) -> &str {
    let norm = pat.trim_start_matches("./").trim_start_matches('/');
    match norm.rfind(['*', '?', '[', ']', '{', '}', '\\']) {
        Some(pos) => &norm[pos + 1..],
        None => norm,
    }
}

fn expand_top_braces(pat: &str) -> Option<Vec<String>> {
    let Some((pre, rest)) = pat.split_once('{') else {
        return Some(vec![pat.to_string()]);
    };
    let (inner, post) = rest.split_once('}')?;
    if [pre, inner, post].iter().any(|s| s.contains(['{', '[', '\\'])) {
        return None;
    }
    let alts: Vec<&str> = inner.split(',').collect();
    (alts.len() <= 16).then(|| alts.into_iter().map(|a| format!("{pre}{a}{post}")).collect())
}

fn globs_may_overlap_single(p_a: &str, p_b: &str) -> bool {
    let (pa, pb) = (glob_literal_prefix(p_a), glob_literal_prefix(p_b));
    if !pa.starts_with(&pb) && !pb.starts_with(&pa) {
        return false;
    }
    let (sa, sb) = (glob_literal_suffix(p_a), glob_literal_suffix(p_b));
    if !sa.ends_with(sb) && !sb.ends_with(sa) {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{LayerDecl, RepoConfig};
    use layr_objects::{GitObjKind, WrappedLayerKey};

    struct TempDir(PathBuf);
    impl std::ops::Deref for TempDir {
        type Target = Path;
        fn deref(&self) -> &Path {
            &self.0
        }
    }
    impl AsRef<Path> for TempDir {
        fn as_ref(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn test_home(tag: &str) -> TempDir {
        let p = std::env::temp_dir().join(format!("layr-layer-{tag}-{}", uuid::Uuid::now_v7()));
        fs::create_dir_all(&p).unwrap();
        TempDir(p)
    }

    fn mk_layer(name: &str, vis: LayerVisibility, paths: &[&str]) -> LayerRecord {
        LayerRecord {
            name: name.into(),
            visibility: vis,
            key_id: None,
            wrapped_keys: Vec::new(),
            paths: paths.iter().map(|s| (*s).into()).collect(),
            remote_url: None,
            created_at: 1,
        }
    }

    fn mk_wk(peer: &str, epoch: u64, signer: Option<&str>, sig: Option<&str>, signed_paths: Option<&[&str]>) -> WrappedLayerKey {
        WrappedLayerKey {
            peer_id: peer.into(),
            ephemeral_pub: format!("eph-{peer}-{epoch}"),
            nonce: format!("nn-{peer}-{epoch}"),
            ciphertext: format!("ct-{peer}-{epoch}"),
            signer_peer_id: signer.map(str::to_string),
            signature_b64: sig.map(str::to_string),
            key_epoch: epoch,
            signed_paths: signed_paths.map(|ps| ps.iter().map(|s| (*s).into()).collect()),
        }
    }

    #[test]
    fn layer_name_validation_router_priority_and_globs_soundness() {
        for bad in ["", "main", ".", "a/b", "a\\b", "..", "a..b"] {
            assert!(validate_non_main_layer_name(bad).is_err(), "must reject '{bad}'");
        }
        assert!(validate_non_main_layer_name("secrets").is_ok());

        // Priority: encrypted beats git regardless of alphabetical name; alphabetical within kind.
        let router = LayerRouter::from_layers(&[
            mk_layer("a-git", LayerVisibility::Git, &["shared/**"]),
            mk_layer("z-priv", LayerVisibility::Private, &["shared/**"]),
            mk_layer("b-git", LayerVisibility::Git, &["docs/**"]),
        ])
        .unwrap();
        assert_eq!(router.layer_for_path("shared/x.txt"), "z-priv");
        assert_eq!(router.layer_for_path("./docs/readme.md"), "b-git");
        assert_eq!(router.layer_for_path("src/main.rs"), MAIN_LAYER);
        assert!(router.could_match_dir("shared/sub"));
        assert!(!router.could_match_dir("unrelated/dir"));

        // Globs overlap: fixed edge cases + soundness check against actual GlobSet matching.
        assert!(!globs_may_overlap("secrets/**", "docs/**"));
        assert!(!globs_may_overlap("**/*.pem", "**/*.rs"));
        assert!(globs_may_overlap("a/{b,c}/**", "a/c/*.txt"));
        assert!(!globs_may_overlap("a/{b,c}/*.txt", "a/d/*.txt"));
        assert!(!strictly_widens_paths(&["a".into(), "a".into()], &["a".into()]));
        assert!(!strictly_widens_paths(&["b".into(), "a".into()], &["a".into(), "b".into()]));
        assert!(strictly_widens_paths(&["a".into(), "b".into()], &["a".into()]));
        #[cfg(unix)]
        assert_eq!(glob_literal_prefix("\\*lit/x"), "*lit/x");
        assert!(globs_may_overlap("\\*lit/x", "*lit/**"));
        assert!(globs_may_overlap("a/{b,{c,d}}", "a/c"));
        assert!(!globs_may_overlap("exact.txt", "docs/**"));
        assert!(globs_may_overlap("docs/**", "docs/a.md"));

        let pats = ["secrets/**", ".env*", "a/{b,c}/**", "*.key", "docs/a.md", "src/**/*.rs", "\\[x\\]/*"];
        let samples = ["secrets/k", ".env.local", "a/b/1", "a/c/2", "x.key", "docs/a.md", "src/x/y.rs", "[x]/1"];
        for a in pats {
            let ma = Glob::new(a).unwrap().compile_matcher();
            for b in pats {
                let mb = Glob::new(b).unwrap().compile_matcher();
                if samples.iter().any(|s| ma.is_match(s) && mb.is_match(s)) {
                    assert!(globs_may_overlap(a, b), "soundness violation for '{a}' vs '{b}'");
                }
            }
        }
    }

    #[test]
    fn merge_wire_layer_tx_trust_boundary_matrix() {
        let home = test_home("wire-merge");
        let repo = Repo::init(&home, "demo").unwrap();

        // Reject non-public main and invalid non-main layer names; allow public main.
        assert!(
            repo.db
                .write(|tx| Repo::merge_wire_layer_tx(tx, &mk_layer("main", LayerVisibility::Public, &[]), false, false, false))
                .is_ok()
        );
        assert!(
            repo.db
                .write(|tx| Repo::merge_wire_layer_tx(tx, &mk_layer("main", LayerVisibility::Private, &[]), false, false, false))
                .is_err()
        );
        assert!(
            repo.db
                .write(|tx| Repo::merge_wire_layer_tx(
                    tx,
                    &mk_layer("../bad", LayerVisibility::Private, &[]),
                    false,
                    false,
                    false
                ))
                .is_err()
        );

        // First insert creates record with NULL local remote_url.
        let mut init = mk_layer("sec", LayerVisibility::Private, &["sec/**"]);
        init.key_id = Some("k1".into());
        init.wrapped_keys = vec![mk_wk("p1", 1, None, None, None)];
        init.remote_url = Some("https://evil.example".into());
        repo.db.write(|tx| Repo::merge_wire_layer_tx(tx, &init, false, false, false)).unwrap();
        let stored = repo.get_layer("sec").unwrap().unwrap();
        assert_eq!(stored.remote_url, None);
        assert_eq!(stored.paths, vec!["sec/**"]);

        // Reject visibility change.
        let bad_vis = mk_layer("sec", LayerVisibility::Git, &["sec/**"]);
        assert!(repo.db.write(|tx| Repo::merge_wire_layer_tx(tx, &bad_vis, true, true, true)).is_err());

        // Untrusted incoming with incompatible key_id preserves existing key_id & recipients.
        let mut incompat = mk_layer("sec", LayerVisibility::Private, &["sec/**", "extra/**"]);
        incompat.key_id = Some("k2".into());
        incompat.wrapped_keys = vec![mk_wk("p2", 9, Some("s"), Some("sig"), Some(&["sec/**"]))];
        repo.db.write(|tx| Repo::merge_wire_layer_tx(tx, &incompat, false, false, false)).unwrap();
        let after = repo.get_layer("sec").unwrap().unwrap();
        assert_eq!(after.key_id.as_deref(), Some("k1"));
        assert_eq!(after.wrapped_keys.len(), 1);
        assert_eq!(after.paths, vec!["sec/**"]);

        // Untrusted same key: upgrades unsigned existing recipient to signed, strips epoch on unsigned new peer.
        let mut same_k = mk_layer("sec", LayerVisibility::Private, &["sec/**", "extra/**"]);
        same_k.key_id = Some("k1".into());
        same_k.wrapped_keys =
            vec![mk_wk("p1", 1, Some("s1"), Some("sig1"), Some(&["sec/**"])), mk_wk("p2", 99, None, None, None)];
        repo.db.write(|tx| Repo::merge_wire_layer_tx(tx, &same_k, false, false, false)).unwrap();
        let after = repo.get_layer("sec").unwrap().unwrap();
        assert!(after.wrapped_keys.iter().find(|w| w.peer_id == "p1").unwrap().is_signed());
        assert_eq!(after.wrapped_keys.iter().find(|w| w.peer_id == "p2").unwrap().key_epoch, 0);
        assert_eq!(after.paths, vec!["sec/**"], "allow_widen_paths=false must keep paths");

        // Untrusted wider signature on existing signed recipient updates wrapped key; equal-length reorder does NOT widen.
        let mut wider = mk_layer("sec", LayerVisibility::Private, &["sec/**", "extra/**"]);
        wider.key_id = Some("k1".into());
        wider.wrapped_keys = vec![mk_wk("p1", 2, Some("s1"), Some("sig2"), Some(&["sec/**", "extra/**"]))];
        repo.db.write(|tx| Repo::merge_wire_layer_tx(tx, &wider, false, false, true)).unwrap();
        let after = repo.get_layer("sec").unwrap().unwrap();
        assert_eq!(after.wrapped_keys.iter().find(|w| w.peer_id == "p1").unwrap().key_epoch, 2);
        assert_eq!(after.paths, vec!["sec/**", "extra/**"]);

        let reorder = mk_layer("sec", LayerVisibility::Private, &["extra/**", "sec/**"]);
        repo.db.write(|tx| Repo::merge_wire_layer_tx(tx, &reorder, false, false, true)).unwrap();
        assert_eq!(repo.get_layer("sec").unwrap().unwrap().paths, vec!["sec/**", "extra/**"]);

        // Untrusted signed_paths None -> Some upgrade, unsigned/older/same-path rejections, and None key_id peer add.
        let mut signed_no_paths = mk_layer("sec", LayerVisibility::Private, &["sec/**"]);
        signed_no_paths.key_id = Some("k1".into());
        signed_no_paths.wrapped_keys = vec![mk_wk("p2", 1, Some("s1"), Some("sig-np"), None)];
        repo.db.write(|tx| Repo::merge_wire_layer_tx(tx, &signed_no_paths, false, false, false)).unwrap();
        let mut upgrade_paths = mk_layer("sec", LayerVisibility::Private, &["sec/**"]);
        upgrade_paths.key_id = Some("k1".into());
        upgrade_paths.wrapped_keys = vec![
            mk_wk("p2", 1, Some("s1"), Some("sig-with-paths"), Some(&["sec/**"])),
            mk_wk("p1", 1, Some("s1"), Some("stale-lower-epoch"), Some(&["sec/**", "extra/**", "z/**"])),
            mk_wk("p1", 5, None, None, None),
        ];
        repo.db.write(|tx| Repo::merge_wire_layer_tx(tx, &upgrade_paths, false, false, false)).unwrap();
        let after = repo.get_layer("sec").unwrap().unwrap();
        assert_eq!(
            after.wrapped_keys.iter().find(|w| w.peer_id == "p2").unwrap().signature_b64.as_deref(),
            Some("sig-with-paths")
        );
        assert_eq!(after.wrapped_keys.iter().find(|w| w.peer_id == "p1").unwrap().key_epoch, 2);

        let mut none_kid_add = mk_layer("sec", LayerVisibility::Private, &["sec/**"]);
        none_kid_add.wrapped_keys = vec![mk_wk("p-none-kid", 7, None, None, None)];
        repo.db.write(|tx| Repo::merge_wire_layer_tx(tx, &none_kid_add, false, false, false)).unwrap();
        assert_eq!(
            repo.get_layer("sec").unwrap().unwrap().wrapped_keys.iter().find(|w| w.peer_id == "p-none-kid").unwrap().key_epoch,
            0
        );

        // Authorized upsert replaces matching peer and keeps unrelated peers.
        let mut upsert = mk_layer("sec", LayerVisibility::Private, &["sec/**"]);
        upsert.key_id = Some("k1".into());
        upsert.wrapped_keys = vec![mk_wk("p1", 3, Some("s1"), Some("sig3"), None)];
        repo.db.write(|tx| Repo::merge_wire_layer_tx(tx, &upsert, true, false, false)).unwrap();
        let after = repo.get_layer("sec").unwrap().unwrap();
        assert_eq!(after.wrapped_keys.len(), 3);
        assert_eq!(after.wrapped_keys.iter().find(|w| w.peer_id == "p1").unwrap().key_epoch, 3);

        // Authorized replace_all replaces all recipients when non-empty, and preserves them if empty.
        let mut empty_rot = mk_layer("sec", LayerVisibility::Private, &[]);
        empty_rot.key_id = Some("k2".into());
        repo.db.write(|tx| Repo::merge_wire_layer_tx(tx, &empty_rot, true, true, false)).unwrap();
        assert_eq!(repo.get_layer("sec").unwrap().unwrap().wrapped_keys.len(), 3);

        let mut rot = mk_layer("sec", LayerVisibility::Private, &[]);
        rot.key_id = Some("k3".into());
        rot.wrapped_keys = vec![mk_wk("p3", 4, Some("s1"), Some("sig4"), None)];
        repo.db.write(|tx| Repo::merge_wire_layer_tx(tx, &rot, true, true, false)).unwrap();
        let after = repo.get_layer("sec").unwrap().unwrap();
        assert_eq!(after.key_id.as_deref(), Some("k3"));
        assert_eq!(after.wrapped_keys.len(), 1);
        assert_eq!(after.wrapped_keys[0].peer_id, "p3");

        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn layer_key_lifecycle_archive_history_signing_and_resign() {
        let home = test_home("key-life");
        let repo = Repo::init(&home, "demo").unwrap();
        repo.create_private_layer("sec", vec!["sec/**".into()]).unwrap();

        // Reject invalid names on archive / history.
        let k1 = LayerKey::from_bytes([1u8; 32]);
        let k2 = LayerKey::from_bytes([2u8; 32]);
        assert!(repo.archive_layer_key("../x", &k1).is_err());
        assert!(repo.archive_layer_key(".", &k1).is_err());
        assert!(repo.layer_key_history("../x").is_empty());

        // Archive twice + dedupe + newest-first order + decryption via archived history key.
        let (_, n1) = repo.archive_layer_key("sec", &k1).unwrap();
        let (_, n1_dup) = repo.archive_layer_key("sec", &k1).unwrap();
        let (_, n2) = repo.archive_layer_key("sec", &k2).unwrap();
        assert_eq!((n1, n1_dup, n2), (1, 1, 2));
        assert_eq!(repo.layer_key_history("sec"), vec![k2.clone(), k1.clone()]);
        assert_eq!(repo.all_layer_keys().unwrap()["sec"].len(), 3);

        let active = repo.layer_keys().unwrap().remove("sec").unwrap();
        // Archiving the active key must not create duplicates in all_layer_keys.
        let (_, n3) = repo.archive_layer_key("sec", &active).unwrap();
        assert_eq!(n3, 3);
        assert_eq!(repo.all_layer_keys().unwrap()["sec"].len(), 3);
        let blob_id = repo.pool.put_private_object(&k1, "sec", "blob", b"old-secret").unwrap();
        assert_eq!(repo.get_private_object_any_key("sec", "blob", &blob_id, Some(&active)).unwrap(), b"old-secret");
        assert!(repo.get_private_object_any_key("unknown", "blob", &blob_id, None).is_err());
        assert!(repo.is_layer_head_readable("main", "0000000000000000000000000000000000000000"));
        repo.create_git_layer("docs-git", vec!["docs/**".into()], None).unwrap();
        assert!(repo.is_layer_head_readable("docs-git", "0000000000000000000000000000000000000000"));
        assert!(!repo.is_layer_head_readable("sec", "0000000000000000000000000000000000000000000000000000000000000000"));

        // sign_layer_wrap + resign_local_wrapped_keys_tx updates local sigs, preserves foreign sigs.
        let foreign = mk_wk("p-foreign", 1, Some("other-signer"), Some("foreign-sig"), Some(&["sec/**"]));
        repo.db
            .write(|tx| {
                let mut l = repo.get_layer("sec")?.unwrap();
                l.wrapped_keys.push(foreign.clone());
                tx.execute(
                    "UPDATE layers SET wrapped_keys_json = ?1 WHERE name = 'sec'",
                    params![serde_json::to_string(&l.wrapped_keys)?],
                )?;
                repo.resign_local_wrapped_keys_tx(tx, "sec", &["sec/**".into(), "keys/**".into()])?;
                repo.resign_local_wrapped_keys_tx(tx, "nonexistent", &["x/**".into()])?;
                Ok(())
            })
            .unwrap();
        let updated = repo.get_layer("sec").unwrap().unwrap();
        let local_wk = updated.wrapped_keys.iter().find(|w| w.peer_id == repo.global_cfg.peer.id).unwrap();
        let payload = local_wk.rotation_signature_payload(
            &repo.project,
            "sec",
            updated.key_id.as_deref().unwrap(),
            &["sec/**".into(), "keys/**".into()],
        );
        assert!(
            crate::verify_peer_signature(
                &repo.global_cfg.peer.sign_public_b64,
                payload.as_bytes(),
                local_wk.signature_b64.as_deref().unwrap()
            )
            .unwrap()
        );
        assert_eq!(
            updated.wrapped_keys.iter().find(|w| w.peer_id == "p-foreign").unwrap().signature_b64.as_deref(),
            Some("foreign-sig")
        );

        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn committed_layr_toml_resolution_and_overlay_routing_matrix() {
        let home = test_home("toml-res");
        let repo = Repo::init(&home, "demo").unwrap();

        let put_tree = |entries: &[(&str, u32, GitOid)]| -> GitOid {
            let mut raw = Vec::new();
            for (name, mode, oid) in entries {
                raw.extend_from_slice(format!("{mode:o} {name}\0").as_bytes());
                raw.extend_from_slice(&oid.0);
            }
            repo.pool.put_git_object(GitObjKind::Tree, &raw).unwrap()
        };
        let put_blob = |b: &[u8]| repo.pool.put_git_object(GitObjKind::Blob, b).unwrap();
        let put_commit = |tree: GitOid| {
            repo.pool
                .put_git_object(
                    GitObjKind::Commit,
                    format!("tree {}\nauthor a <a@b> 1 +0000\ncommitter a <a@b> 1 +0000\n\nc\n", tree.to_hex()).as_bytes(),
                )
                .unwrap()
        };

        let valid_blob = put_blob(b"[layers.priv]\nvisibility = \"private\"\npaths = [\"priv/**\"]\n");
        let bad_toml_blob = put_blob(b"not = [valid\n");
        let t_absent = put_tree(&[]);
        let t_sub = put_tree(&[("target.toml", 0o100644, valid_blob)]);
        let t_blob = put_tree(&[("layr.toml", 0o100644, valid_blob)]);
        let t_bad_toml = put_tree(&[("layr.toml", 0o100644, bad_toml_blob)]);
        let t_dir = put_tree(&[("layr.toml", 0o040000, t_absent)]);
        let t_abs = put_tree(&[("layr.toml", 0o120000, put_blob(b"/etc/passwd"))]);
        let t_escape = put_tree(&[("layr.toml", 0o120000, put_blob(b"../escape.toml"))]);
        let t_dotdot_ok = put_tree(&[("sub", 0o040000, t_sub), ("layr.toml", 0o120000, put_blob(b"sub/../sub/target.toml"))]);
        let t_trail_dir = put_tree(&[("sub", 0o040000, t_sub), ("layr.toml", 0o120000, put_blob(b"sub/"))]);
        let t_trail_file = put_tree(&[("f", 0o100644, valid_blob), ("layr.toml", 0o120000, put_blob(b"f/"))]);
        let t_dang = put_tree(&[("layr.toml", 0o120000, put_blob(b"missing.toml"))]);
        let t_loop = put_tree(&[("layr.toml", 0o120000, put_blob(b"layr.toml"))]);
        let t_nondir = put_tree(&[("a", 0o100644, valid_blob), ("layr.toml", 0o120000, put_blob(b"a/b"))]);
        let t_8hop = put_tree(&[
            ("h1", 0o120000, put_blob(b"h2")),
            ("h2", 0o120000, put_blob(b"h3")),
            ("h3", 0o120000, put_blob(b"h4")),
            ("h4", 0o120000, put_blob(b"h5")),
            ("h5", 0o120000, put_blob(b"h6")),
            ("h6", 0o120000, put_blob(b"h7")),
            ("h7", 0o120000, put_blob(b"target")),
            ("target", 0o100644, valid_blob),
            ("layr.toml", 0o120000, put_blob(b"h1")),
        ]);
        let t_9hop = put_tree(&[
            ("h1", 0o120000, put_blob(b"h2")),
            ("h2", 0o120000, put_blob(b"h3")),
            ("h3", 0o120000, put_blob(b"h4")),
            ("h4", 0o120000, put_blob(b"h5")),
            ("h5", 0o120000, put_blob(b"h6")),
            ("h6", 0o120000, put_blob(b"h7")),
            ("h7", 0o120000, put_blob(b"h8")),
            ("h8", 0o120000, put_blob(b"target")),
            ("target", 0o100644, valid_blob),
            ("layr.toml", 0o120000, put_blob(b"h1")),
        ]);

        assert!(matches!(repo.resolve_committed_layr_toml(&t_absent, "0000").unwrap(), CommittedToml::Absent));
        assert!(matches!(repo.resolve_committed_layr_toml(&t_blob, "0000").unwrap(), CommittedToml::Blob(o) if o == valid_blob));
        assert!(
            matches!(repo.resolve_committed_layr_toml(&t_dotdot_ok, "0000").unwrap(), CommittedToml::Blob(o) if o == valid_blob)
        );
        assert!(matches!(repo.resolve_committed_layr_toml(&t_8hop, "0000").unwrap(), CommittedToml::Blob(o) if o == valid_blob));
        assert!(matches!(repo.resolve_committed_layr_toml(&t_9hop, "0000").unwrap(), CommittedToml::Malformed(_)));
        assert!(matches!(repo.resolve_committed_layr_toml(&t_dir, "0000").unwrap(), CommittedToml::Absent));
        assert!(matches!(repo.resolve_committed_layr_toml(&t_abs, "0000").unwrap(), CommittedToml::Absent));
        assert!(matches!(repo.resolve_committed_layr_toml(&t_escape, "0000").unwrap(), CommittedToml::Absent));
        assert!(matches!(repo.resolve_committed_layr_toml(&t_trail_dir, "0000").unwrap(), CommittedToml::Absent));
        assert!(matches!(repo.resolve_committed_layr_toml(&t_trail_file, "0000").unwrap(), CommittedToml::Malformed(_)));
        assert!(matches!(repo.resolve_committed_layr_toml(&t_dang, "0000").unwrap(), CommittedToml::Malformed(_)));
        assert!(matches!(repo.resolve_committed_layr_toml(&t_loop, "0000").unwrap(), CommittedToml::Malformed(_)));
        assert!(matches!(repo.resolve_committed_layr_toml(&t_nondir, "0000").unwrap(), CommittedToml::Malformed(_)));

        // Raw Git commit (not in SQLite commits table) loads tracked config cleanly; malformed obeys tolerate_parse_err.
        let raw_ok_c = put_commit(t_blob).to_hex();
        let raw_bad_c = put_commit(t_dang).to_hex();
        let raw_bad_toml_c = put_commit(t_bad_toml).to_hex();
        let loaded = repo.db.read(|c| repo.load_committed_tracked_config_opt(c, &raw_ok_c, false)).unwrap().unwrap();
        assert!(loaded.layers.contains_key("priv"));
        assert!(repo.db.read(|c| repo.load_committed_tracked_config_opt(c, &raw_bad_c, false)).is_err());
        assert!(repo.db.read(|c| repo.load_committed_tracked_config_opt(c, &raw_bad_c, true)).unwrap().is_none());
        assert!(repo.db.read(|c| repo.load_committed_tracked_config_opt(c, &raw_bad_toml_c, false)).is_err());
        assert!(repo.db.read(|c| repo.load_committed_tracked_config_opt(c, &raw_bad_toml_c, true)).unwrap().is_none());

        // Strict vs tolerant effective_layers_with_head on directory and corrupt-TOML layr.toml.
        let main_dir = PathBuf::from(repo.get_line("main").unwrap().unwrap().path);
        fs::create_dir(main_dir.join("layr.toml")).unwrap();
        assert!(repo.effective_layers_with_head(&main_dir, None, true).is_err());
        assert!(repo.effective_layers_with_head(&main_dir, None, false).is_ok());
        fs::remove_dir(main_dir.join("layr.toml")).unwrap();
        fs::write(main_dir.join("layr.toml"), b"broken = [\n").unwrap();
        assert!(repo.effective_layers_with_head(&main_dir, None, true).is_err());
        assert!(repo.effective_layers_with_head(&main_dir, None, false).is_ok());
        fs::remove_file(main_dir.join("layr.toml")).unwrap();

        // Lazy main line with missing commit OID returns DB layers gracefully.
        repo.db
            .write(|tx| {
                tx.execute("UPDATE lines SET mount_kind = 'lazy' WHERE name = 'main'", [])?;
                Ok(())
            })
            .unwrap();
        assert_eq!(repo.committed_layers_at_mode(Some(&"aa".repeat(20)), false).unwrap().len(), 1);
        repo.db
            .write(|tx| {
                tx.execute("UPDATE lines SET mount_kind = 'native' WHERE name = 'main'", [])?;
                Ok(())
            })
            .unwrap();

        // Overlay, union_encrypted_layers, and verify_tracked_encrypted_declarations_preserved.
        let db_layers = vec![
            mk_layer("main", LayerVisibility::Public, &[]),
            mk_layer("sec", LayerVisibility::Private, &["sec/**"]),
            mk_layer("zgit", LayerVisibility::Git, &["docs/**"]),
            mk_layer("pub2", LayerVisibility::Public, &["pub2/**"]),
            mk_layer("upg", LayerVisibility::Git, &["upg/**"]),
        ];
        let mut cfg = RepoConfig::default();
        cfg.layers.insert(
            "main".into(),
            LayerDecl { visibility: "public".into(), paths: vec!["*".into()], paths_set: true, ..Default::default() },
        );
        cfg.layers
            .insert("empty".into(), LayerDecl { visibility: "git".into(), paths: vec![], paths_set: true, ..Default::default() });
        cfg.layers.insert(
            "shadow".into(),
            LayerDecl { visibility: "git".into(), paths: vec!["sec/**".into()], paths_set: true, ..Default::default() },
        );
        cfg.layers.insert(
            "sec".into(),
            LayerDecl { visibility: "private".into(), paths: vec!["sec2/**".into()], paths_set: true, ..Default::default() },
        );
        cfg.layers.insert(
            "zgit".into(),
            LayerDecl { visibility: "git".into(), paths: vec!["docs2/**".into()], paths_set: true, ..Default::default() },
        );
        cfg.layers.insert(
            "pub2".into(),
            LayerDecl { visibility: "git".into(), paths: vec!["other/**".into()], paths_set: true, ..Default::default() },
        );
        cfg.layers.insert(
            "upg".into(),
            LayerDecl { visibility: "private".into(), paths: vec!["upg/**".into()], paths_set: true, ..Default::default() },
        );
        let overlaid = repo.overlay_config_layers(&db_layers, &cfg);
        assert!(!overlaid.iter().any(|l| l.name == "shadow" || l.name == "empty"));
        assert_eq!(overlaid.iter().find(|l| l.name == "sec").unwrap().paths, vec!["sec/**", "sec2/**"]);
        assert_eq!(overlaid.iter().find(|l| l.name == "zgit").unwrap().paths, vec!["docs2/**"]);
        assert_eq!(overlaid.iter().find(|l| l.name == "pub2").unwrap().paths, vec!["pub2/**"]);
        assert!(overlaid.iter().find(|l| l.name == "upg").unwrap().visibility.is_encrypted());

        let mut union_base = vec![mk_layer("u", LayerVisibility::Git, &["u/**"])];
        Repo::union_encrypted_layers(&mut union_base, vec![mk_layer("u", LayerVisibility::Private, &["u/**"])]);
        assert!(union_base[0].visibility.is_encrypted());
        assert!(Repo::verify_tracked_encrypted_declarations_preserved(&cfg, &RepoConfig::default(), &db_layers).is_err());

        // Routing guard rejects encrypted removal, narrowing, visibility flip, and higher-priority git overlap.
        assert!(repo.verify_layer_routing_preserved(&db_layers, &[mk_layer("main", LayerVisibility::Public, &[])]).is_err());
        assert!(repo.verify_layer_routing_preserved(&db_layers, &[mk_layer("sec", LayerVisibility::Private, &[])]).is_err());
        assert!(repo.verify_layer_routing_preserved(&db_layers, &[mk_layer("sec", LayerVisibility::Git, &["sec/**"])]).is_err());
        let mut overlap = db_layers.clone();
        overlap.push(mk_layer("agit", LayerVisibility::Git, &["docs/**"]));
        assert!(repo.verify_layer_routing_preserved(&db_layers, &overlap).is_err());
        let mut lower_prio = db_layers.clone();
        lower_prio.push(mk_layer("zzgit", LayerVisibility::Git, &["docs/**"]));
        assert!(repo.verify_layer_routing_preserved(&db_layers, &lower_prio).is_ok());

        // sync_declared_layers_with_remote_trust + apply_prepared_layer_sync_tx + verify_main_commit_routing_safe.
        repo.create_private_layer("priv", vec!["priv/**".into()]).unwrap();
        fs::write(
            main_dir.join("layr.toml"),
            "[layers.priv]\nvisibility = \"private\"\npaths = [\"priv/**\", \"priv2/**\"]\n\n[layers.ext]\nvisibility = \"git\"\npaths = [\"ext/**\"]\nremote = \"origin\"\n",
        ).unwrap();
        let git_layers = repo.sync_declared_layers_with_remote_trust(Some(&main_dir), true).unwrap();
        assert_eq!(git_layers.iter().map(|l| l.name.as_str()).collect::<Vec<_>>(), vec!["ext"]);
        assert_eq!(repo.get_layer("priv").unwrap().unwrap().paths, vec!["priv/**", "priv2/**"]);

        // Zero-row UpdateEncryptedPaths (visibility mismatch) must not touch wrapped keys.
        let before_wks = repo.get_layer("priv").unwrap().unwrap().wrapped_keys;
        repo.db
            .write(|tx| {
                repo.apply_prepared_layer_sync_tx(
                    tx,
                    &[LayerSyncOp::UpdateEncryptedPaths {
                        name: "priv".into(),
                        vis: LayerVisibility::Asset,
                        paths: vec!["priv/**".into(), "priv2/**".into(), "priv3/**".into()],
                    }],
                )
            })
            .unwrap();
        assert_eq!(repo.get_layer("priv").unwrap().unwrap().wrapped_keys, before_wks);

        assert!(repo.verify_main_commit_routing_safe(Some(&raw_ok_c), &raw_ok_c).is_ok());
        assert!(repo.verify_main_commit_routing_safe(Some(&raw_ok_c), &put_commit(t_absent).to_hex()).is_err());

        let _ = fs::remove_dir_all(&home);
    }
}
