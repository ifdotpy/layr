//! Coordinates background peer object GC with concurrent push/probe/write handlers.

use anyhow::{anyhow, Result};
use layr_objects::{GitOid, ObjectId};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{OwnedRwLockReadGuard, RwLock};

const DEFAULT_PIN_TTL: Duration = Duration::from_secs(1800);
const OPPORTUNISTIC_PRUNE_INTERVAL: Duration = Duration::from_secs(300);

struct GcPins {
    blobs: HashMap<ObjectId, Instant>,
    git: HashMap<GitOid, Instant>,
    last_prune: Instant,
    pin_ttl: Duration,
}

impl GcPins {
    fn prune(&mut self, now: Instant, ttl: Duration) {
        self.blobs.retain(|_, at| now.saturating_duration_since(*at) < ttl);
        self.git.retain(|_, at| now.saturating_duration_since(*at) < ttl);
        self.last_prune = now;
    }
}

/// Shared read/write coordinator and short-lived object pin table for `PeerServer`.
pub struct GcCoordinator {
    lock: Arc<RwLock<()>>,
    pins: Arc<Mutex<GcPins>>,
}

impl Default for GcCoordinator {
    fn default() -> Self { Self::new() }
}

impl GcCoordinator {
    pub fn new() -> Self {
        Self {
            lock: Arc::new(RwLock::new(())),
            pins: Arc::new(Mutex::new(GcPins {
                blobs: HashMap::new(), git: HashMap::new(),
                last_prune: Instant::now(), pin_ttl: DEFAULT_PIN_TTL,
            })),
        }
    }

    /// Acquire a shared guard preventing concurrent GC during probe/upload/commit.
    pub async fn read_owned(&self) -> OwnedRwLockReadGuard<()> { self.lock.clone().read_owned().await }

    /// Pin verified or freshly stored objects until metadata commit or pin TTL expiry.
    pub fn pin_objects(&self, blobs: &[ObjectId], git: &[GitOid]) {
        if blobs.is_empty() && git.is_empty() { return; }
        let now = Instant::now();
        let mut pins = self.pins.lock().unwrap_or_else(|e| e.into_inner());
        if now.saturating_duration_since(pins.last_prune) >= OPPORTUNISTIC_PRUNE_INTERVAL {
            let ttl = pins.pin_ttl;
            pins.prune(now, ttl);
        }
        for &id in blobs { pins.blobs.insert(id, now); }
        for &oid in git { pins.git.insert(oid, now); }
    }

    /// Run a blocking GC cycle exclusively against probe/upload/commit handlers,
    /// passing all currently pinned blob and Git OIDs younger than `pin_ttl`.
    pub async fn run_exclusive<F, R>(&self, pin_ttl: Duration, f: F) -> Result<R>
    where
        F: FnOnce(&HashSet<ObjectId>, &HashSet<GitOid>) -> Result<R> + Send + 'static,
        R: Send + 'static,
    {
        let (guard, pins) = (self.lock.clone().write_owned().await, self.pins.clone());
        tokio::task::spawn_blocking(move || {
            let _guard = guard;
            let (pinned_blobs, pinned_git) = {
                let now = Instant::now();
                let mut p = pins.lock().unwrap_or_else(|e| e.into_inner());
                p.pin_ttl = pin_ttl.max(DEFAULT_PIN_TTL);
                p.prune(now, pin_ttl);
                (p.blobs.keys().copied().collect(), p.git.keys().copied().collect())
            };
            f(&pinned_blobs, &pinned_git)
        }).await.map_err(|e| anyhow!("GC task panicked: {e}"))?
    }
}
