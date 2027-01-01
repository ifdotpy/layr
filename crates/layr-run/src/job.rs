//! A live log doubles as a liveness lock. Only the worker signals its own unreaped child.
use anyhow::{Context, Result, bail};
use layr_core::{CheckDecl, LayerRouter, Repo, repo::WorkTree};
use layr_objects::{
    ObjectId,
    fsutil::{open_nofollow, opt_io},
};
use serde_json::{Value, json};
use std::collections::BTreeSet;
#[cfg(unix)]
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, ErrorKind, Read, Seek, SeekFrom, Write};
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock};
#[cfg(unix)]
use std::sync::{Condvar, LazyLock};
use std::thread;
use std::time::Duration;

#[derive(Debug)]
pub struct Job {
    pub id: String,
    path: PathBuf,
    _owner: Option<File>,
    stored: OnceLock<ObjectId>,
    pub log_error: Arc<OnceLock<String>>,
    pub cache_warnings: Mutex<Vec<String>>,
    absent_outputs: OnceLock<BTreeSet<String>>,
    /// An intermediate comparison only needs the exit status and log.
    pub transient: bool,
    pub notify: Option<fn(Value)>,
    pub relay: Option<fn(bool, &[u8])>,
    pub outputs: OnceLock<(Value, File)>,
    /// Keep a work tree pinned until its report and GC root are committed together.
    pub work: OnceLock<WorkTree>,
}

impl Job {
    pub fn new(repo: &Repo, notify: Option<fn(Value)>) -> Result<Self> {
        let id = format!("run-{}", uuid::Uuid::now_v7().simple());
        fs::create_dir_all(repo.project_dir.join("runs"))?;
        let path = Self::path(repo, &id)?;
        let _barrier = repo.pool.lock_gc_shared()?;
        #[cfg(not(unix))]
        let owner = {
            File::create_new(&path)?;
            let lock = Self::lock_path(&path);
            let f = File::create_new(&lock).inspect_err(|_| drop(fs::remove_file(&path)))?;
            f.lock().inspect_err(|_| {
                let _ = fs::remove_file(&lock);
                let _ = fs::remove_file(&path);
            })?;
            f
        };
        #[cfg(unix)]
        let owner = {
            let f = File::create_new(&path)?;
            f.lock()?;
            f
        };
        Ok(Self {
            id,
            path,
            _owner: Some(owner),
            stored: OnceLock::new(),
            transient: false,
            notify,
            relay: None,
            work: OnceLock::new(),
            outputs: OnceLock::new(),
            log_error: Arc::default(),
            cache_warnings: Mutex::default(),
            absent_outputs: OnceLock::new(),
        })
    }

    fn path(repo: &Repo, id: &str) -> Result<PathBuf> {
        if id.len() != 36 || !id.starts_with("run-") || !id[4..].bytes().all(|b| b.is_ascii_hexdigit()) {
            bail!("invalid run ID");
        }
        Ok(repo.validated_project_subdir("runs").context("missing runs directory")?.join(format!(".{id}.log")))
    }

    #[cfg(not(unix))]
    fn lock_path(path: &Path) -> PathBuf {
        path.with_extension("log.lock")
    }

    pub fn writer(&self) -> Result<File> {
        Ok(File::options().append(true).open(&self.path)?)
    }
    pub fn reader(&self) -> Result<File> {
        Ok(File::open(&self.path)?)
    }

    pub fn log_ref(&self) -> Option<String> {
        self.stored.get().map(ObjectId::to_hex)
    }

    pub fn store(&self, repo: &Repo) -> Option<ObjectId> {
        if self.log_error.get().is_some() {
            return None;
        }
        if let Some(id) = self.stored.get() {
            return Some(*id);
        }
        match self.reader().and_then(|f| repo.pool.put_file(f)) {
            Ok(id) => {
                let _ = self.stored.set(id);
                Some(id)
            }
            Err(e) => {
                let _ = self.log_error.set(e.to_string());
                None
            }
        }
    }

    pub fn check(&self) -> Result<()> {
        if self.path.with_extension("cancel").try_exists()? {
            bail!("run cancelled");
        }
        Ok(())
    }

    pub(crate) fn execute(&self, cmd: &mut Command) -> Result<i32> {
        self.execute_with_log(cmd, self.writer()?)
    }

    fn execute_with_log(&self, cmd: &mut Command, log: File) -> Result<i32> {
        self.check()?;
        let (mut reader, writer) = io::pipe()?;
        cmd.stdin(Stdio::null()).stdout(writer.try_clone()?);
        if self.relay.is_some() {
            drop(writer);
            cmd.stderr(Stdio::piped());
        } else {
            cmd.stderr(writer);
        }
        #[cfg(unix)]
        if self.notify.is_some() {
            std::os::unix::process::CommandExt::process_group(cmd, 0);
        }
        let mut child = cmd.spawn()?;
        cmd.stdout(Stdio::null()).stderr(Stdio::null());
        let error = self.log_error.clone();
        let relay = self.relay;
        let pump = move |input: &mut dyn Read, stderr: bool| -> Result<()> {
            let mut buf = [0; 16384];
            loop {
                let n = input.read(&mut buf)?;
                if n == 0 {
                    return Ok(());
                }
                if let Some(emit) = relay {
                    emit(stderr, &buf[..n]);
                }
                // A failed recording must not close a producer's pipe or block its next write.
                if error.get().is_none()
                    && let Err(e) = (&log).write_all(&buf[..n])
                {
                    let _ = error.set(e.to_string());
                }
            }
        };
        if let Some(mut err) = child.stderr.take() {
            let streams = thread::scope(|s| {
                let t = s.spawn(|| pump(&mut err, true));
                pump(&mut reader, false).and(t.join().unwrap())
            });
            let code = super::exit_code(child.wait()?);
            streams?;
            return Ok(code);
        }
        // Keep the leader unreaped until all writers close, so its group ID cannot be reused.
        let drain = thread::spawn(move || pump(&mut reader, false));
        if self.notify.is_none() {
            let code = super::exit_code(child.wait()?);
            drain.join().unwrap()?;
            return Ok(code);
        }
        loop {
            if drain.is_finished()
                && let Some(status) = child.try_wait()?
            {
                drain.join().unwrap()?;
                return Ok(super::exit_code(status));
            }
            if let Err(e) = self.check() {
                #[cfg(unix)]
                unsafe {
                    libc::kill(-(child.id() as i32), libc::SIGKILL);
                }
                let _ = child.kill();
                child.wait()?;
                return Err(e);
            }
            thread::sleep(Duration::from_millis(25));
        }
    }

    // Use the same no-follow traversal before and after the command. Only a
    // definite absence at launch makes an output eligible for collection.
    #[cfg(unix)]
    fn open_output(root: &Path, path: &str) -> io::Result<File> {
        use rustix::fs::{Mode, OFlags, openat};
        let mut file = File::open(root)?;
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        for name in path.split('/') {
            if matches!(name, "" | "." | "..") || name.eq_ignore_ascii_case(".git") {
                return Err(io::Error::other("invalid output path"));
            }
            file = openat(&file, name, flags, Mode::empty())?.into();
        }
        Ok(file)
    }

    #[cfg(not(unix))]
    fn open_output(root: &Path, path: &str) -> io::Result<File> {
        let mut cur = root.to_path_buf();
        let mut it = path.split('/').peekable();
        while let Some(name) = it.next() {
            if matches!(name, "" | "." | "..") || name.eq_ignore_ascii_case(".git") {
                return Err(io::Error::other("invalid output path"));
            }
            cur.push(name);
            if it.peek().is_some() {
                open_nofollow(&cur, false, true)?;
            }
        }
        open_nofollow(&cur, false, false)
    }

    pub(crate) fn prepare_outputs(&self, root: &Path, decl: &CheckDecl) {
        self.absent_outputs.get_or_init(|| {
            decl.artifacts
                .iter()
                .chain(&decl.metrics)
                .filter(|p| Self::open_output(root, p).is_err_and(|e| e.kind() == ErrorKind::NotFound))
                .cloned()
                .collect()
        });
    }

    /// Hold GC off only from the first output write until publication of the report.
    pub(crate) fn collect(
        &self,
        repo: &Repo,
        root: &Path,
        commit_oid: Option<&str>,
        decl: &CheckDecl,
        slots: Option<usize>,
    ) -> Result<()> {
        if decl.artifacts.is_empty() && decl.metrics.is_none() {
            return Ok(());
        }
        let barrier = repo.pool.lock_gc_shared()?;
        let router = LayerRouter::from_layers(&repo.effective_layers_with_head(root, commit_oid, false)?)?;
        let mut out = json!({"slots":slots});
        for path in decl.artifacts.iter().chain(&decl.metrics) {
            let capture = || -> Result<Value> {
                if router.layer_for_path(path) != "main" {
                    bail!("not a public output");
                }
                if !self.absent_outputs.get().is_some_and(|paths| paths.contains(path)) {
                    bail!("output already present or inaccessible before execution");
                }
                let file = Self::open_output(root, path)?;
                let meta = file.metadata()?;
                #[cfg(unix)]
                let aliased = meta.nlink() != 1;
                #[cfg(windows)]
                let aliased = is_hardlinked(&file)?;
                #[cfg(not(any(unix, windows)))]
                let aliased = true;
                if !meta.is_file() || aliased {
                    bail!("expected a regular file without aliases");
                }
                Ok(json!(repo.pool.put_file(file)?.to_hex()))
            };
            match capture() {
                Ok(oid) => out["artifacts"][path] = oid,
                Err(e) => out["output_errors"][path] = json!(e.to_string()),
            }
        }
        if let Some(path) = &decl.metrics
            && let Some(id) = out["artifacts"][path].as_str()
        {
            let bytes = repo.pool.blob_window(&ObjectId::from_hex(id)?, 0, 65537)?;
            match serde_json::from_slice::<Value>(&bytes) {
                Ok(m) if bytes.len() <= 65536 && m.is_object() => out["metrics"] = m,
                _ => out["output_errors"][path] = json!("expected a metrics object up to 64 KiB"),
            }
        }
        self.outputs.set((out, barrier)).ok();
        Ok(())
    }

    /// If retention fails, keep the command outcome beside its log until GC. Readers may open it
    /// while the worker still holds its lock, so it appears complete or not at all.
    pub fn fallback(&self, value: &Value) -> Result<()> {
        let (tmp, bytes) = (self.path.with_extension("result.tmp"), serde_json::to_vec(value)?);
        let mut file = File::create_new(&tmp)?;
        let publish = file.write_all(&bytes).and_then(|()| fs::rename(&tmp, self.path.with_extension("result")));
        if publish.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        Ok(publish?)
    }

    /// Wait for the worker to release its lock, at most `limit`, then take a shared lock on `log`.
    /// The kernel wakes a waiter on release, so completion is seen without polling. A timed wait
    /// shares one waiter thread and descriptor per live log in this process, so repeated
    /// timeouts (for example in `layr mcp serve`) never add threads or descriptors.
    #[cfg(unix)]
    fn lock_within(log: &File, limit: Option<Duration>) -> Result<bool> {
        type Waiter = (Mutex<bool>, Condvar);
        static WAITERS: LazyLock<Mutex<HashMap<(u64, u64), Arc<Waiter>>>> = LazyLock::new(Default::default);
        let Some(limit) = limit else {
            retry_eintr(|| log.lock_shared())?;
            return Ok(true);
        };
        if limit.is_zero() {
            return Ok(false);
        }
        let meta = log.metadata()?;
        let key = (meta.dev(), meta.ino());
        let waiter = {
            let mut waiters = WAITERS.lock().unwrap();
            if let Some(w) = waiters.get(&key) {
                w.clone()
            } else {
                let (probe, w) = (log.try_clone()?, Arc::new((Mutex::new(false), Condvar::new())));
                let shared = w.clone();
                thread::Builder::new().name("layr-run-wait".into()).spawn(move || {
                    // An error ends the wait too; the caller's own try_lock_shared decides the outcome.
                    let _ = retry_eintr(|| probe.lock_shared());
                    // Forget the key while `probe` still pins the inode, so a new log that reuses
                    // the inode number never joins this finished wait.
                    {
                        let mut waiters = WAITERS.lock().unwrap();
                        if waiters.get(&key).is_some_and(|w| Arc::ptr_eq(w, &shared)) {
                            waiters.remove(&key);
                        }
                    }
                    drop(probe);
                    *shared.0.lock().unwrap() = true;
                    shared.1.notify_all();
                })?;
                waiters.insert(key, w.clone());
                w
            }
        };
        let done = waiter.1.wait_timeout_while(waiter.0.lock().unwrap(), limit, |done| !*done).unwrap().0;
        if !*done {
            return Ok(false);
        }
        match log.try_lock_shared() {
            Ok(()) => Ok(true),
            Err(fs::TryLockError::WouldBlock) => Ok(false),
            Err(fs::TryLockError::Error(e)) => Err(e.into()),
        }
    }

    #[cfg(not(unix))]
    fn lock_within(log: &File, limit: Option<Duration>) -> Result<bool> {
        let Some(limit) = limit else {
            log.lock_shared()?;
            return Ok(true);
        };
        let deadline = std::time::Instant::now() + limit;
        loop {
            match log.try_lock_shared() {
                Ok(()) => return Ok(true),
                Err(fs::TryLockError::WouldBlock) if std::time::Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(25));
                }
                Err(fs::TryLockError::WouldBlock) => return Ok(false),
                Err(fs::TryLockError::Error(e)) => return Err(e.into()),
            }
        }
    }

    /// `None` reads the current state. `Some(None)` waits until the run ends. `Some(Some(limit))`
    /// waits at most `limit`; only a still-live run is then marked `timed_out`.
    pub fn inspect(
        repo: &Repo,
        id: &str,
        wait: Option<Option<Duration>>,
        cancel: bool,
        cursor: Option<u64>,
        artifact: Option<&str>,
    ) -> Result<Value> {
        let path = Self::path(repo, id)?;
        let mut log = opt_io(open_nofollow(&path, false, false))?;
        let request = path.with_extension("cancel");
        let (mut state, mut live) = ("lost", false);
        if let Some(f) = &log {
            if !f.metadata()?.is_file() {
                bail!("invalid run log");
            }
            #[cfg(unix)]
            let lock_file = Some(f);
            #[cfg(not(unix))]
            let lock_owned = opt_io(open_nofollow(&Self::lock_path(&path), false, false))?;
            #[cfg(not(unix))]
            let lock_file = lock_owned.as_ref();
            if let Some(lf) = lock_file {
                match lf.try_lock_shared() {
                    Err(fs::TryLockError::WouldBlock) => {
                        if cancel
                            && let Err(e) = File::create_new(&request)
                            && e.kind() != ErrorKind::AlreadyExists
                        {
                            return Err(e.into());
                        }
                        // Cancellation always waits for cleanup.
                        let done = match if cancel { Some(None) } else { wait } {
                            Some(limit) => Self::lock_within(lf, limit)?,
                            None => false,
                        };
                        if !done {
                            live = true;
                            state = if repo.project_dir.join("runs").join(id).exists() { "running" } else { "queued" };
                        }
                    }
                    Err(fs::TryLockError::Error(e)) => return Err(e.into()),
                    Ok(()) => {}
                }
            }
        }
        let saved: Option<(String, String)> =
            repo.db.query_opt("SELECT report, object_id FROM run_logs WHERE run_id=?1", [id], |r| Ok((r.get(0)?, r.get(1)?)))?;
        // The worker commits its report before it releases the lock, so a saved or fallback
        // report is terminal even while the lock is still held.
        let mut timed_out = false;
        let mut value = if let Some((report, _)) = &saved {
            serde_json::from_str(report)?
        } else if let Ok(f) = open_nofollow(&path.with_extension("result"), false, false) {
            serde_json::from_reader(f)?
        } else if log.is_some() {
            timed_out = live && wait.is_some();
            json!({"state":state})
        } else {
            bail!("unknown or expired run {id} (only the 32 most recent runs are retained)");
        };
        value["id"] = json!(id);
        if timed_out {
            value["timed_out"] = json!(true);
        }
        if cancel {
            let _ = fs::remove_file(request);
        }
        // A live run has no artifacts yet; report it rather than fail the lookup.
        if let Some(pos) = cursor.or(artifact.map(|_| 0))
            && !(timed_out && artifact.is_some())
        {
            const LIMIT: usize = 16384;
            let mut chunk = vec![];
            if let Some(name) = artifact {
                let oid = value["artifacts"][name].as_str().context("missing artifact")?;
                chunk = repo.pool.blob_window(&ObjectId::from_hex(oid)?, pos, LIMIT)?;
            } else if let Some(f) = log.as_mut() {
                f.seek(SeekFrom::Start(pos))?;
                f.take(LIMIT as u64).read_to_end(&mut chunk)?;
            } else if let Some((_, oid)) = saved
                && !oid.is_empty()
            {
                chunk = repo.pool.blob_window(&ObjectId::from_hex(&oid)?, pos, LIMIT)?;
            }
            value["cursor"] = json!(pos + chunk.len() as u64);
            match String::from_utf8(chunk) {
                Ok(text) => value["log"] = json!(text),
                Err(binary) => value["bytes"] = json!(binary.into_bytes()),
            }
        }
        Ok(value)
    }
}

#[cfg(windows)]
fn is_hardlinked(file: &File) -> io::Result<bool> {
    use std::ffi::c_void;
    use std::os::windows::io::AsRawHandle;
    // Win32 BY_HANDLE_FILE_INFORMATION: 10 DWORDs before nNumberOfLinks, 2 DWORDs after.
    #[repr(C)]
    #[derive(Default)]
    struct FileInfo {
        _head: [u32; 10],
        links: u32,
        _tail: [u32; 2],
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetFileInformationByHandle(file: *mut c_void, info: *mut FileInfo) -> i32;
    }
    let mut info = FileInfo::default();
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(info.links != 1)
}

#[cfg(unix)]
pub(crate) fn retry_eintr(mut lock: impl FnMut() -> io::Result<()>) -> io::Result<()> {
    loop {
        match lock() {
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            result => return result,
        }
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        if !self.path.with_extension("result").exists() {
            let _ = fs::remove_file(&self.path);
        }
        let _ = fs::remove_file(self.path.with_extension("cancel"));
        drop(self._owner.take());
        #[cfg(not(unix))]
        let _ = fs::remove_file(Self::lock_path(&self.path));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fallback_result_appears_whole_or_not_at_all() -> Result<()> {
        let home = std::env::temp_dir().join(format!("fallback-{}", uuid::Uuid::now_v7()));
        let repo = Repo::init(&home, "test")?;
        let job = Job::new(&repo, None)?;
        let (result, tmp) = (job.path.with_extension("result"), job.path.with_extension("result.tmp"));
        // A failed publish leaves neither a partial result nor its staging file.
        fs::create_dir(&result)?;
        assert!(job.fallback(&json!({"exit_code":7})).is_err());
        assert!(!tmp.exists() && result.is_dir());
        fs::remove_dir(&result)?;
        job.fallback(&json!({"exit_code":7}))?;
        assert_eq!(serde_json::from_slice::<Value>(&fs::read(&result)?)?["exit_code"], 7);
        assert!(!tmp.exists());
        drop(job);
        fs::remove_dir_all(home)?;
        Ok(())
    }

    #[test]
    fn unavailable_recording_never_closes_or_stalls_the_command_pipe() -> Result<()> {
        let home = std::env::temp_dir().join(format!("log-{}", uuid::Uuid::now_v7()));
        let repo = Repo::init(&home, "test")?;
        for plain in [false, true] {
            let mut job = Job::new(&repo, None)?;
            if plain {
                job.relay = Some(|_, _| {});
            }
            let mut command = Command::new("sh");
            command.args(["-c", "head -c 1000000 /dev/zero && head -c 1000000 /dev/zero >&2 && exit 43"]);
            // A read-only descriptor deterministically rejects writes without filling the disk.
            assert_eq!(job.execute_with_log(&mut command, job.reader()?)?, 43);
            assert!(job.log_error.get().is_some());
            assert!(job.store(&repo).is_none());
        }
        fs::remove_dir_all(home)?;
        Ok(())
    }

    #[test]
    fn job_log_read_write_and_inspect_work_while_owner_lock_held() -> Result<()> {
        let home = std::env::temp_dir().join(format!("job-live-{}", uuid::Uuid::now_v7()));
        let repo = Repo::init(&home, "test")?;
        let job = Job::new(&repo, None)?;
        let id = job.id.clone();
        #[cfg(windows)]
        let mut cmd = {
            let mut c = Command::new("cmd");
            c.args(["/c", "echo hi"]);
            c
        };
        #[cfg(not(windows))]
        let mut cmd = {
            let mut c = Command::new("sh");
            c.args(["-c", "echo hi"]);
            c
        };
        assert_eq!(job.execute(&mut cmd)?, 0);
        assert!(job.log_error.get().is_none(), "unexpected log_error: {:?}", job.log_error.get());
        let mut direct = String::new();
        job.reader()?.read_to_string(&mut direct)?;
        assert!(direct.contains("hi"), "expected hi in direct log read, got {direct:?}");
        let inspected = Job::inspect(&repo, &id, None, false, Some(0), None)?;
        assert_eq!(inspected["state"], "queued");
        assert!(inspected["log"].as_str().is_some_and(|s| s.contains("hi")), "unexpected inspect: {inspected}");
        assert!(job.store(&repo).is_some(), "storing live job log must succeed");
        drop(job);
        assert!(!home.join("projects/test/runs").join(format!(".{id}.log")).exists());
        #[cfg(not(unix))]
        assert!(!home.join("projects/test/runs").join(format!(".{id}.log.lock")).exists());
        fs::remove_dir_all(home)?;
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn hardlink_check_detects_aliased_file() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("job-hlink-{}", uuid::Uuid::now_v7()));
        fs::create_dir_all(&dir)?;
        let a = dir.join("a.txt");
        let b = dir.join("b.txt");
        fs::write(&a, b"data")?;
        assert!(!is_hardlinked(&File::open(&a)?)?);
        fs::hard_link(&a, &b)?;
        assert!(is_hardlinked(&File::open(&a)?)?);
        fs::remove_dir_all(dir)?;
        Ok(())
    }
}
