//! Cross-platform, daemonless FIFO machine lease scheduler for `layr run` (#456, #455).
//!
//! Coordinates concurrent agent builds, tests, and exclusive benchmarks across all projects
//! under a user's `$LAYR_HOME/leases` directory using POSIX `flock(2)`:
//! - **Shared N slots** (default 1, configurable via `--slots` or `LAYR_RUN_SLOTS`).
//! - **Exclusive mode (`--exclusive`)** waits for all active leases to drain and blocks new
//!   shared arrivals strictly in **FIFO** order (only the oldest waiting ticket promotes).
//! - **Crash safety:** each live holder owns a `LOCK_SH` fd on its ticket file; crashed owners
//!   are automatically reaped by the next entrant via `LOCK_EX | LOCK_NB`.
//! - **Explicit `LOCK_UN` on drop:** both mutex and ticket guards call `flock(LOCK_UN)` before
//!   closing so a concurrently forked child never keeps the lease held (#448).
//! - **Nested re-entrancy:** spawned commands inherit `LAYR_LEASE_TICKET=<ticket>`. A nested
//!   `layr run` independently opens and `LOCK_SH`s that live ticket (consuming 0 extra slots),
//!   while refusing a shared→exclusive upgrade immediately.

use anyhow::{bail, Result};

/// Environment variable passed to child commands carrying the active ticket filename.
pub const LEASE_TICKET_ENV: &str = "LAYR_LEASE_TICKET";
/// Environment variable setting default shared slot capacity when `--slots` is omitted.
pub const RUN_SLOTS_ENV: &str = "LAYR_RUN_SLOTS";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LeaseMode {
    Shared { slots: Option<usize> },
    Exclusive,
    Disabled,
}

impl Default for LeaseMode {
    fn default() -> Self {
        Self::Shared { slots: None }
    }
}

#[cfg(unix)]
mod imp {
    use super::{LeaseMode, LEASE_TICKET_ENV, RUN_SLOTS_ENV};
    use anyhow::{anyhow, bail, Context, Result};
    use std::fs::{self, File, OpenOptions};
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::thread;
    use std::time::Duration;

    const POLL_INTERVAL: Duration = Duration::from_millis(25);

    struct FlockGuard {
        file: File,
        owner_pid: u32,
    }

    fn retry_eintr(mut f: impl FnMut() -> std::io::Result<()>) -> std::io::Result<()> {
        loop {
            match f() {
                Ok(()) => return Ok(()),
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
    }

    impl FlockGuard {
        fn lock_exclusive(path: &Path) -> Result<Self> {
            let file = open_rw_0600(path)?;
            retry_eintr(|| file.lock())?;
            Ok(Self {
                file,
                owner_pid: std::process::id(),
            })
        }

        fn lock_shared(file: File) -> Result<Self> {
            retry_eintr(|| file.lock_shared())?;
            Ok(Self {
                file,
                owner_pid: std::process::id(),
            })
        }
    }

    impl Drop for FlockGuard {
        fn drop(&mut self) {
            if std::process::id() == self.owner_pid {
                // Explicitly unlock before closing so any concurrently forked child that inherited
                // this descriptor cannot keep the shared open file description locked (#448).
                let _ = retry_eintr(|| self.file.unlock());
            }
        }
    }

    fn open_rw_0600(path: &Path) -> Result<File> {
        let f = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(path)
            .with_context(|| format!("open lease file {}", path.display()))?;
        let _ = f.set_permissions(fs::Permissions::from_mode(0o600));
        Ok(f)
    }

    fn is_valid_ticket_name(name: &str) -> bool {
        !name.is_empty()
            && !name.contains('/')
            && !name.contains('\\')
            && !name.contains("..")
            && (name.starts_with("active-") || name.starts_with("wait-"))
    }

    fn ticket_is_exclusive(name: &str) -> bool {
        // Format: `{wait|active}-{seq:020}-{s|x}-{nonce}`
        name.split('-').nth(2) == Some("x")
    }

    fn ticket_seq(name: &str) -> Option<u64> {
        name.split('-').nth(1)?.parse::<u64>().ok()
    }

    fn read_slots_from_file(path: &Path) -> Option<usize> {
        let raw = fs::read_to_string(path).ok()?;
        for line in raw.lines() {
            if let Some(rest) = line.strip_prefix("slots=") {
                if let Ok(n) = rest.trim().parse::<usize>() {
                    if n > 0 {
                        return Some(n);
                    }
                }
            }
        }
        None
    }

    fn resolve_requested_slots(explicit: Option<usize>) -> Result<Option<usize>> {
        if let Some(n) = explicit {
            if n == 0 {
                bail!("--slots must be >= 1 (got 0)");
            }
            return Ok(Some(n));
        }
        if let Ok(raw) = std::env::var(RUN_SLOTS_ENV) {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                let n: usize = trimmed
                    .parse()
                    .map_err(|_| anyhow!("invalid {RUN_SLOTS_ENV}='{trimmed}' (expected integer >= 1)"))?;
                if n == 0 {
                    bail!("{RUN_SLOTS_ENV} must be >= 1 (got 0)");
                }
                return Ok(Some(n));
            }
        }
        Ok(None)
    }

    /// Return true (and remove `path`) if no live process holds `LOCK_SH` on it.
    fn reap_if_dead(path: &Path) -> bool {
        if let Ok(probe) = OpenOptions::new().read(true).write(true).open(path) {
            if probe.try_lock().is_ok() {
                let _ = fs::remove_file(path);
                let _ = retry_eintr(|| probe.unlock());
                return true;
            }
        }
        false
    }

    /// Reap crashed/orphaned tickets whose independently opened fd accepts `LOCK_EX | LOCK_NB`.
    fn reap_dead_tickets(lease_dir: &Path) -> Result<(Vec<String>, Vec<String>, u64)> {
        let mut active = Vec::new();
        let mut waiting = Vec::new();
        let mut max_seq = 0u64;

        for entry in fs::read_dir(lease_dir)? {
            let entry = entry?;
            let fname = entry.file_name().to_string_lossy().into_owned();
            if !fname.starts_with("active-") && !fname.starts_with("wait-") {
                continue;
            }
            if reap_if_dead(&entry.path()) {
                continue;
            }
            if let Some(seq) = ticket_seq(&fname) {
                max_seq = max_seq.max(seq);
            }
            if fname.starts_with("active-") {
                active.push(fname);
            } else {
                waiting.push(fname);
            }
        }
        active.sort();
        waiting.sort();
        Ok((active, waiting, max_seq))
    }

    /// Held machine lease guard. Automatically unlocks (`LOCK_UN`) and cleans up its ticket on drop.
    pub struct MachineLease {
        lease_dir: PathBuf,
        mutex_path: PathBuf,
        ticket_name: Option<String>,
        ticket_guard: Option<FlockGuard>,
    }

    impl MachineLease {
        pub fn acquire(home: &Path, mode: LeaseMode) -> Result<Self> {
            Self::acquire_with_inherited(
                home,
                mode,
                std::env::var(LEASE_TICKET_ENV).ok().as_deref(),
            )
        }

        pub fn acquire_with_inherited(
            home: &Path,
            mode: LeaseMode,
            inherited_ticket: Option<&str>,
        ) -> Result<Self> {
            Self::acquire_for(home, mode, inherited_ticket, None)
        }

        pub fn acquire_for(home: &Path, mode: LeaseMode, inherited_ticket: Option<&str>, job: Option<&crate::Job>) -> Result<Self> {
            let lease_dir = home.join("leases");
            let mutex_path = lease_dir.join("mutex.lock");
            if matches!(mode, LeaseMode::Disabled) {
                return Ok(Self {
                    lease_dir,
                    mutex_path,
                    ticket_name: None,
                    ticket_guard: None,
                });
            }

            let requested_slots = match mode {
                LeaseMode::Shared { slots } => resolve_requested_slots(slots)?,
                LeaseMode::Exclusive => None,
                LeaseMode::Disabled => unreachable!(),
            };

            fs::create_dir_all(&lease_dir)?;
            let _ = fs::set_permissions(&lease_dir, fs::Permissions::from_mode(0o700));

            // 1. Check nested re-entrancy via inherited ticket name.
            if let Some(raw_tid) = inherited_ticket.map(str::trim).filter(|s| !s.is_empty()) {
                if raw_tid.starts_with("active-") && is_valid_ticket_name(raw_tid) {
                    let _mtx = FlockGuard::lock_exclusive(&mutex_path)?;
                    let ticket_path = lease_dir.join(raw_tid);
                    if ticket_path.is_file() && !reap_if_dead(&ticket_path) {
                        if matches!(mode, LeaseMode::Exclusive) && !ticket_is_exclusive(raw_tid) {
                            bail!(
                                "cannot upgrade nested shared machine lease ({raw_tid}) to --exclusive; run the exclusive command outside the shared lease"
                            );
                        }
                        let f = OpenOptions::new().read(true).write(true).open(&ticket_path)?;
                        let guard = FlockGuard::lock_shared(f)?;
                        return Ok(Self {
                            lease_dir,
                            mutex_path,
                            ticket_name: Some(raw_tid.to_string()),
                            ticket_guard: Some(guard),
                        });
                    }
                }
            }

            // 2. Enqueue a monotonically ordered waiting ticket under the coordinator mutex.
            let kind_char = match mode {
                LeaseMode::Exclusive => "x",
                LeaseMode::Shared { .. } => "s",
                LeaseMode::Disabled => unreachable!(),
            };
            let nonce = uuid::Uuid::now_v7().simple().to_string();
            let (wait_name, active_name, ticket_guard) = {
                let _mtx = FlockGuard::lock_exclusive(&mutex_path)?;
                let (_active, _waiting, max_seq) = reap_dead_tickets(&lease_dir)?;
                let seq = max_seq.saturating_add(1);
                let wait_name = format!("wait-{seq:020}-{kind_char}-{nonce}");
                let active_name = format!("active-{seq:020}-{kind_char}-{nonce}");
                let wait_path = lease_dir.join(&wait_name);
                let file = open_rw_0600(&wait_path)?;
                let guard = FlockGuard::lock_shared(file)?;
                (wait_name, active_name, guard)
            };

            // Keep cleanup safe if admission errors (e.g. conflicting explicit slot limit).
            let mut lease = Self {
                lease_dir: lease_dir.clone(),
                mutex_path: mutex_path.clone(),
                ticket_name: Some(wait_name.clone()),
                ticket_guard: Some(ticket_guard),
            };

            // 3. Strictly FIFO promotion loop.
            loop {
                if let Some(job) = job { job.check()?; }
                let promoted = {
                    let _mtx = FlockGuard::lock_exclusive(&mutex_path)?;
                    let (active, waiting, _) = reap_dead_tickets(&lease_dir)?;

                    // Determine active capacity from existing *shared* active tickets (an active
                    // exclusive ticket does not constrain shared slot capacity for subsequent runs).
                    let existing_cap = active
                        .iter()
                        .filter(|a| !ticket_is_exclusive(a))
                        .find_map(|a| read_slots_from_file(&lease_dir.join(a)));
                    let capacity = match (existing_cap, requested_slots) {
                        (Some(cur), Some(req)) if cur != req => {
                            bail!(
                                "conflicting machine lease slot capacity: active busy period uses {cur} slot(s), but caller explicitly requested {req}"
                            );
                        }
                        (Some(cur), _) => cur,
                        (None, Some(req)) => req,
                        (None, None) => 1,
                    };

                    let is_oldest_waiter = waiting.first().map(String::as_str) == Some(wait_name.as_str());
                    let has_active_exclusive = active.iter().any(|a| ticket_is_exclusive(a));
                    let can_promote = is_oldest_waiter
                        && match mode {
                            LeaseMode::Exclusive => active.is_empty(),
                            LeaseMode::Shared { .. } => {
                                !has_active_exclusive && active.len() < capacity
                            }
                            LeaseMode::Disabled => true,
                        };

                    if can_promote {
                        let wait_path = lease_dir.join(&wait_name);
                        let active_path = lease_dir.join(&active_name);
                        if let Some(ref mut g) = lease.ticket_guard {
                            let _ = g.file.set_len(0);
                            if matches!(mode, LeaseMode::Exclusive) {
                                let _ = writeln!(g.file, "pid={}", std::process::id());
                            } else {
                                let _ = writeln!(g.file, "slots={capacity}\npid={}", std::process::id());
                            }
                            let _ = g.file.flush();
                        }
                        fs::rename(&wait_path, &active_path)?;
                        lease.ticket_name = Some(active_name.clone());
                        true
                    } else {
                        false
                    }
                };

                if promoted {
                    return Ok(lease);
                }
                thread::sleep(POLL_INTERVAL);
            }
        }

        pub(crate) fn capacity(&self) -> Option<usize> {
            read_slots_from_file(&self.lease_dir.join(self.ticket_id()?))
        }

        /// Active ticket name to propagate via `LAYR_LEASE_TICKET` into child commands.
        pub fn ticket_id(&self) -> Option<&str> {
            self.ticket_name.as_deref()
        }
    }

    impl Drop for MachineLease {
        fn drop(&mut self) {
            // Release our `LOCK_SH` explicitly BEFORE probing whether any nested holder remains.
            self.ticket_guard.take();
            if let Some(ref name) = self.ticket_name {
                if let Ok(_mtx) = FlockGuard::lock_exclusive(&self.mutex_path) {
                    let _ = reap_if_dead(&self.lease_dir.join(name));
                }
            }
        }
    }
}

#[cfg(not(unix))]
mod imp {
    use super::LeaseMode;
    use anyhow::{bail, Result};
    use std::path::Path;

    pub struct MachineLease;

    impl MachineLease {
        pub(crate) fn capacity(&self) -> Option<usize> { None }
        pub fn acquire_for(home: &Path, mode: LeaseMode, inherited: Option<&str>, _: Option<&crate::Job>) -> Result<Self> {
            Self::acquire_with_inherited(home, mode, inherited)
        }
        pub fn acquire(_home: &Path, mode: LeaseMode) -> Result<Self> {
            Self::acquire_with_inherited(_home, mode, None)
        }

        pub fn acquire_with_inherited(
            _home: &Path,
            mode: LeaseMode,
            _inherited_ticket: Option<&str>,
        ) -> Result<Self> {
            if matches!(mode, LeaseMode::Disabled) {
                return Ok(Self);
            }
            bail!("machine lease scheduling is currently supported on Unix (Linux/macOS); pass `--no-lease` to bypass")
        }

        pub fn ticket_id(&self) -> Option<&str> {
            None
        }
    }
}

pub use imp::MachineLease;

/// Helper to build a [`LeaseMode`] from CLI flags (`--exclusive`, `--slots`, `--no-lease`).
pub fn resolve_lease_mode(exclusive: bool, slots: Option<usize>, no_lease: bool) -> Result<LeaseMode> {
    if slots == Some(0) {
        bail!("--slots must be >= 1");
    }
    if no_lease {
        if exclusive {
            bail!("--no-lease and --exclusive cannot be combined");
        }
        return Ok(LeaseMode::Disabled);
    }
    if exclusive {
        return Ok(LeaseMode::Exclusive);
    }
    Ok(LeaseMode::Shared { slots })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::Duration;

    fn tmp_home(name: &str) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!(
            "layr2-lease-{}-{}-{}",
            name,
            std::process::id(),
            uuid::Uuid::now_v7().simple()
        ));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn shared_slots_and_fifo_exclusive_barrier_prevent_starvation() {
        let home = tmp_home("fifo");

        // Acquire 2 shared slots (capacity = 2)
        let s1 = MachineLease::acquire_with_inherited(&home, LeaseMode::Shared { slots: Some(2) }, None).unwrap();
        let s2 = MachineLease::acquire_with_inherited(&home, LeaseMode::Shared { slots: Some(2) }, None).unwrap();

        let order = Arc::new(Mutex::new(Vec::<&'static str>::new()));

        // Queue exclusive waiter while s1 & s2 hold
        let h_ex = {
            let home = home.clone();
            let order = order.clone();
            thread::spawn(move || {
                let _ex = MachineLease::acquire_with_inherited(&home, LeaseMode::Exclusive, None).unwrap();
                order.lock().unwrap().push("exclusive");
                thread::sleep(Duration::from_millis(60));
            })
        };
        thread::sleep(Duration::from_millis(60));

        // Queue a 3rd shared waiter AFTER exclusive -> FIFO must hold it behind exclusive!
        let h_s3 = {
            let home = home.clone();
            let order = order.clone();
            thread::spawn(move || {
                let _s3 = MachineLease::acquire_with_inherited(&home, LeaseMode::Shared { slots: None }, None).unwrap();
                order.lock().unwrap().push("shared-after-exclusive");
            })
        };
        thread::sleep(Duration::from_millis(60));

        // Release s1 only: capacity has a free slot now, but exclusive is ahead in FIFO!
        drop(s1);
        thread::sleep(Duration::from_millis(80));
        assert!(order.lock().unwrap().is_empty(), "shared waiter must NOT overtake queued exclusive");

        // Release s2 -> exclusive runs first, then shared-after-exclusive runs!
        drop(s2);
        h_ex.join().unwrap();
        h_s3.join().unwrap();

        assert_eq!(*order.lock().unwrap(), vec!["exclusive", "shared-after-exclusive"]);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn nested_reentrancy_reuses_slot_and_rejects_shared_to_exclusive_upgrade() {
        let home = tmp_home("reentrant");

        // Capacity = 1
        let parent = MachineLease::acquire_with_inherited(&home, LeaseMode::Shared { slots: Some(1) }, None).unwrap();
        let tid = parent.ticket_id().unwrap().to_string();

        // Nested shared succeeds immediately without deadlocking on capacity=1
        let child = MachineLease::acquire_with_inherited(
            &home,
            LeaseMode::Shared { slots: None },
            Some(&tid),
        )
        .unwrap();
        assert_eq!(child.ticket_id(), Some(tid.as_str()));

        // Nested shared -> exclusive MUST fail fast
        let err = MachineLease::acquire_with_inherited(&home, LeaseMode::Exclusive, Some(&tid))
            .err()
            .expect("upgrade to exclusive must fail");
        assert!(err.to_string().contains("upgrade"), "got: {err}");

        // Even if parent drops before child, ticket stays alive while child holds LOCK_SH
        drop(parent);
        assert!(home.join("leases").join(&tid).is_file());
        drop(child);
        assert!(!home.join("leases").join(&tid).exists());

        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn stale_unheld_ticket_is_reaped_automatically() {
        let home = tmp_home("reap");
        let lease_dir = home.join("leases");
        std::fs::create_dir_all(&lease_dir).unwrap();
        // Plant a crashed/orphaned exclusive ticket with no live flock holder
        let stale = lease_dir.join("active-00000000000000000001-x-deadbeef");
        std::fs::write(&stale, "slots=1\npid=999999\n").unwrap();

        let lease = MachineLease::acquire_with_inherited(&home, LeaseMode::Shared { slots: Some(1) }, None).unwrap();
        assert!(!stale.exists(), "stale unheld ticket must be reaped");
        drop(lease);
        let _ = std::fs::remove_dir_all(&home);
    }
}
