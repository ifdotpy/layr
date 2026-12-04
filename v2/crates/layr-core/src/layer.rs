//! Stacked `Layer` path routing and key management (ADR-0003).

use crate::config::LocalPeerConfig;
use crate::model::{LayerRecord, LayerVisibility};
use anyhow::{anyhow, Result};
use globset::{Glob, GlobSet, GlobSetBuilder};
use layr_objects::{unwrap_layer_key, LayerKey};
use std::collections::BTreeMap;

/// Maps relative workspace file paths to their owning `Layer` (upper private layers
/// match first; unmatched paths belong to base `Layer("main")`).
pub struct LayerRouter {
    rules: Vec<(String, GlobSet)>,
}

impl LayerRouter {
    pub fn from_layers(layers: &[LayerRecord]) -> Result<Self> {
        let mut rules = Vec::new();
        for layer in layers {
            if layer.name == "main" {
                continue;
            }
            let mut builder = GlobSetBuilder::new();
            for pat in &layer.paths {
                builder.add(Glob::new(pat)?);
            }
            rules.push((layer.name.clone(), builder.build()?));
        }
        Ok(Self { rules })
    }

    pub fn layer_for_path(&self, rel_path: &str) -> &str {
        let norm = rel_path.trim_start_matches("./");
        for (name, set) in &self.rules {
            if set.is_match(norm) {
                return name.as_str();
            }
        }
        "main"
    }
}

/// Unwrap all private layer keys authorized for the local peer.
pub fn unlock_peer_layers(
    layers: &[LayerRecord],
    local_peer: &LocalPeerConfig,
) -> Result<BTreeMap<String, LayerKey>> {
    let my_sec = local_peer.box_secret_bytes()?;
    let mut keys = BTreeMap::new();
    for layer in layers {
        if layer.visibility != LayerVisibility::Private {
            continue;
        }
        if let Some(wrapped) = layer.wrapped_keys.iter().find(|w| w.peer_id == local_peer.id) {
            let key = unwrap_layer_key(wrapped, &layer.name, &my_sec)
                .map_err(|e| anyhow!("unlock layer '{}': {e}", layer.name))?;
            keys.insert(layer.name.clone(), key);
        }
    }
    Ok(keys)
}
