//! Filesystem session
//!
//! A session runs a filesystem implementation while it is being mounted to a specific mount
//! point. A session begins by mounting the filesystem and ends by unmounting it. While the
//! filesystem is mounted, the session loop receives, dispatches and replies to kernel requests
//! for filesystem operations under its mount point.

use std::borrow::Cow;
use std::cell::Cell;
use std::fs::File;
use std::io;
use std::os::fd::AsFd;
use std::os::fd::BorrowedFd;
use std::os::fd::OwnedFd;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::thread::JoinHandle;
use std::thread::{self};

use log::debug;
use log::error;
use log::info;
use log::warn;
use nix::unistd::Uid;
use nix::unistd::geteuid;
use parking_lot::Mutex;
use parking_lot::RwLock;
use parking_lot::RwLockReadGuard;

use crate::Errno;
use crate::Filesystem;
use crate::KernelConfig;
use crate::MountOption;
use crate::ReplyEmpty;
use crate::Request;
use crate::channel::Channel;
use crate::channel::ChannelSender;
use crate::dev_fuse::DevFuse;
use crate::interrupt::InFlight;
use crate::ll;
use crate::ll::Operation;
use crate::ll::ResponseErrno;
use crate::ll::Version;
use crate::ll::flags::init_flags::InitFlags;
use crate::ll::fuse_abi as abi;
use crate::mnt::Mount;
use crate::mnt::Unmount;
use crate::mnt::mount_options::Config;
use crate::mnt::mount_options::check_option_conflicts;
use crate::notify::Notifier;
use crate::read_buf::FuseReadBuf;
use crate::reply::Reply;
use crate::reply::ReplyRaw;
use crate::reply::ReplySender;
use crate::request::RequestWithSender;

/// The max size of write requests from the kernel. The absolute minimum is 4k,
/// FUSE recommends at least 128k, max 16M. The FUSE default is 16M on macOS
/// and 128k on other systems.
pub(crate) const MAX_WRITE_SIZE: usize = 16 * 1024 * 1024;

/// Identifies a spawned session, so that a `BackgroundSession` can tell whether it is
/// being dropped or joined from one of that session's own threads. 0 is no session
static NEXT_SESSION_ID: AtomicU64 = AtomicU64::new(1);

thread_local! {
    /// The spawned session this thread runs, or 0. Set on the session's background
    /// thread and inherited by its worker threads, which run the filesystem callbacks
    static CURRENT_SESSION: Cell<u64> = const { Cell::new(0) };
}

/// The spawned session this thread runs, or 0
pub(crate) fn current_session() -> u64 {
    CURRENT_SESSION.get()
}

/// Has this thread, which runs filesystem callbacks, count as one of the session `id`'s own
pub(crate) fn set_current_session(id: u64) {
    CURRENT_SESSION.set(id);
}

/// The minimum write size the kernel will honor: process_init_reply() in the
/// kernel's fs/fuse/inode.c clamps a smaller negotiated max_write up to 4096,
/// so advertising less would not stop larger write requests from arriving.
pub(crate) const MIN_WRITE_SIZE: usize = 4096;

#[derive(Default, Debug, Eq, PartialEq, Clone, Copy)]
/// How requests should be filtered based on the calling UID.
///
/// # macOS
///
/// With macFUSE, nothing below fuser keeps other users out: its FSKit backend implements
/// neither `allow_other` nor `allow_root`. [`Owner`](Self::Owner) is therefore enforced by
/// fuser alone, as [`RootAndOwner`](Self::RootAndOwner) is, so it allows root too and has the
/// same limits. The requests that macFUSE makes itself, as when it mounts, read as root's.
///
/// macFUSE's FSKit backend says who makes a request on macOS 27 or later only. Before macOS 27
/// every request reads as root's, and mounting fails unless the session allows
/// [`All`](Self::All).
pub enum SessionACL {
    /// Allow requests from any user. Corresponds to the `allow_other` mount option.
    All,
    /// Allow requests from root. Corresponds to the `allow_root` mount option.
    ///
    /// The kernel has no such option, so this mounts with `allow_other` and fuser refuses
    /// requests from other users itself, as libfuse does. Requests on a handle that is
    /// already open (reads, writes, releases and the like) are let through whoever sends
    /// them, since the open was checked.
    ///
    /// Only requests reach fuser, though, and the kernel answers some from its caches, which
    /// every user can then see: names and attributes within their TTLs, and file data and
    /// directory listings once opened. If [`open()`](crate::Filesystem::open) or
    /// [`opendir()`](crate::Filesystem::opendir) replies `ENOSYS`, the kernel stops sending
    /// opens, so those are never checked either. To keep other users out, use
    /// [`MountOption::DefaultPermissions`](crate::MountOption::DefaultPermissions) with
    /// accurate permissions, so that the kernel checks every access itself.
    ///
    /// That is no remedy with macFUSE on macOS, which mounts with `noowners`: macOS ignores
    /// the owner that a filesystem reports, so permissions do not tell users apart. macFUSE
    /// may also answer requests from its own caches, and let a process that opens a file share
    /// a handle that another process opened, without an open that fuser could refuse. To keep
    /// other users out there, mount where they cannot reach the mount point, as in a directory
    /// that only its owner may enter (mode 0700).
    RootAndOwner,
    /// Allow requests from the owning UID. This is FUSE's default mode of operation, in which
    /// the kernel itself keeps other users out.
    ///
    /// Not with macFUSE on macOS: there this allows root too, and is enforced by fuser alone,
    /// with the limits of [`RootAndOwner`](Self::RootAndOwner).
    #[default]
    Owner,
}

impl SessionACL {
    /// Returns the mount option string for the kernel, fusermount and MFMount().
    /// Both `All` and `RootAndOwner` map to `allow_other` - the kernel only
    /// understands `allow_other`, and fuser enforces the root-only restriction internally.
    #[cfg(any(fuser_mount_impl = "pure-rust", fuser_mount_impl = "fskit"))]
    pub(crate) fn to_mount_option(self) -> Option<&'static str> {
        match self {
            SessionACL::All | SessionACL::RootAndOwner => Some("allow_other"),
            SessionACL::Owner => None,
        }
    }
}

/// Holds the filesystem and calls its `destroy` exactly once: on `FUSE_DESTROY`, or else
/// when the session ends or is dropped. No other method runs during or after it: every
/// dispatch, and every interrupt passed on, holds `destroyed` for reading, and `destroy` holds
/// it for writing.
#[derive(Debug)]
pub(crate) struct FilesystemHolder<FS: Filesystem> {
    pub(crate) fs: Option<FS>,
    destroyed: RwLock<bool>,
}

impl<FS: Filesystem> FilesystemHolder<FS> {
    pub(crate) fn new(fs: FS) -> Self {
        Self {
            fs: Some(fs),
            destroyed: RwLock::new(false),
        }
    }

    /// Held while a request is dispatched, which holds off `destroy` until it returns.
    /// None once `destroy` has been called, when requests are no longer dispatched.
    pub(crate) fn begin_dispatch(&self) -> Option<RwLockReadGuard<'_, bool>> {
        let destroyed = self.destroyed.read();
        (!*destroyed).then_some(destroyed)
    }

    /// Held while an interrupt is passed to the filesystem. Unlike `begin_dispatch`, not held
    /// off by a `destroy` that waits for the requests being dispatched, so that one waiting
    /// for its interrupt can return. None once `destroy` has been called
    pub(crate) fn begin_interrupt(&self) -> Option<RwLockReadGuard<'_, bool>> {
        let destroyed = self.destroyed.read_recursive();
        (!*destroyed).then_some(destroyed)
    }

    /// Waits for requests being dispatched to return, then calls `destroy` unless it
    /// already has been
    pub(crate) fn destroy(&self) {
        let mut destroyed = self.destroyed.write();
        if !*destroyed {
            *destroyed = true;
            if let Some(fs) = &self.fs {
                fs.destroy();
            }
        }
    }
}

impl<FS: Filesystem> Drop for FilesystemHolder<FS> {
    fn drop(&mut self) {
        self.destroy();
    }
}

#[derive(Debug)]
struct UmountOnDrop {
    mount: Arc<Mutex<Option<Mount>>>,
}

impl UmountOnDrop {
    fn umount(&self) -> io::Result<()> {
        try_umount(&self.mount)
    }
}

impl Drop for UmountOnDrop {
    fn drop(&mut self) {
        // The last try
        if let Some(mount) = self.mount.lock().take() {
            if let Err(e) = mount.umount(Unmount::Final) {
                warn!("Failed to umount filesystem: {}", e);
            }
        }
    }
}

/// Unmounts a session's mount, unless that was done already. A mount that could not be
/// unmounted is kept: for another try, and for the session's end
fn try_umount(mount: &Mutex<Option<Mount>>) -> io::Result<()> {
    let mut mount = mount.lock();
    if let Some(mounted) = mount.as_mut() {
        mounted.try_umount()?;
        *mount = None;
    }
    Ok(())
}

/// The session data structure
#[cfg(target_os = "linux")]
struct FatalHandler(Arc<dyn Fn() + Send + Sync>);

#[cfg(target_os = "linux")]
impl std::fmt::Debug for FatalHandler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("FatalHandler(..)")
    }
}

/// The session data structure
#[derive(Debug)]
pub struct Session<FS: Filesystem> {
    /// Filesystem operation implementations. None after `destroy` called.
    pub(crate) filesystem: FilesystemHolder<FS>,
    /// Communication channel to the kernel driver
    pub(crate) ch: Channel,
    /// Handle to the mount.  Dropping this unmounts.
    mount: UmountOnDrop,
    /// Whether to restrict access to owner, root + owner, or unrestricted
    /// Used to implement `allow_root` and `auto_unmount`
    pub(crate) allowed: SessionACL,
    /// User that launched the fuser process
    pub(crate) session_owner: Uid,
    /// FUSE protocol version, as reported by the kernel.
    /// The field is set to `Some` when the init message is received.
    pub(crate) proto_version: Option<Version>,
    /// Capabilities agreed with the kernel during init. Some request layouts depend on
    /// them, so the event loops need them to parse correctly
    pub(crate) negotiated: InitFlags,
    /// Everything the kernel advertised during init, whether or not it was requested.
    /// Some operations are honoured by the kernel without being negotiated, so this,
    /// not `negotiated`, says whether the kernel can perform them
    pub(crate) kernel_capabilities: InitFlags,
    pub(crate) config: Config,
    /// Optional connection-specific callback invoked once if a runtime `io_uring` queue fails or
    /// panics after startup (layr patch: lets `FuseHub` abort the connection without pathname umount).
    #[cfg(target_os = "linux")]
    on_uring_fatal: Option<FatalHandler>,
}

impl<FS: Filesystem> AsFd for Session<FS> {
    /// The FUSE device fd the session reads requests from, e.g. to pass it to another
    /// process.
    ///
    /// On macOS there is no such fd: macFUSE's FSKit backend connects through its MFMount
    /// framework, and the NFS backend within the process. This returns a placeholder
    /// (`/dev/null`) that is not connected to the session, so do not poll or read it.
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.ch.as_fd()
    }
}

impl<FS: Filesystem> Session<FS> {
    /// Create a new session by mounting the given filesystem to the given mountpoint
    /// # Errors
    /// Returns an error if the options are incorrect, or if the fuse device can't be mounted.
    pub fn new<P: AsRef<Path>>(
        filesystem: FS,
        mountpoint: P,
        options: &Config,
    ) -> io::Result<Session<FS>> {
        check_option_conflicts(options)?;

        crate::mnt::check_auto_unmount(&options.mount_options, options.acl)?;

        let mountpoint = mountpoint.as_ref();
        info!("Mounting {}", mountpoint.display());
        let (file, mount) = Mount::new(mountpoint, &options.mount_options, options.acl)?;
        #[allow(unused_mut)]
        let mut allowed = options.acl;
        #[cfg(fuser_mount_impl = "fskit")]
        if file.mf_channel.is_some() {
            allowed = crate::mnt::mfmount::filtered_acl(allowed);
        }

        let ch = Channel::new(file);

        let mut session = Session {
            filesystem: FilesystemHolder::new(filesystem),
            ch,
            mount: UmountOnDrop {
                mount: Arc::new(Mutex::new(Some(mount))),
            },
            allowed,
            session_owner: geteuid(),
            proto_version: None,
            negotiated: InitFlags::empty(),
            kernel_capabilities: InitFlags::empty(),
            config: options.clone(),
            #[cfg(target_os = "linux")]
            on_uring_fatal: None,
        };

        session.handshake()?;

        Ok(session)
    }

    /// Wrap an existing /dev/fuse file descriptor. This doesn't mount the
    /// filesystem anywhere; that must be done separately.
    ///
    /// Not supported on macOS, which has no FUSE device to wrap: macFUSE's FSKit backend
    /// connects through its MFMount framework, and the NFS backend within the process.
    pub fn from_fd(
        filesystem: FS,
        fd: OwnedFd,
        acl: SessionACL,
        config: Config,
    ) -> io::Result<Self> {
        Self::from_channel(
            filesystem,
            Channel::new(Arc::new(DevFuse::new(File::from(fd)))),
            acl,
            config,
        )
    }

    /// A session over a connection that is not mounted here
    pub(crate) fn from_channel(
        filesystem: FS,
        ch: Channel,
        acl: SessionACL,
        config: Config,
    ) -> io::Result<Self> {
        let mut session = Session {
            filesystem: FilesystemHolder::new(filesystem),
            ch,
            mount: UmountOnDrop {
                mount: Arc::new(Mutex::new(None)),
            },
            allowed: acl,
            session_owner: geteuid(),
            proto_version: None,
            negotiated: InitFlags::empty(),
            kernel_capabilities: InitFlags::empty(),
            config,
            #[cfg(target_os = "linux")]
            on_uring_fatal: None,
        };

        session.handshake()?;

        Ok(session)
    }

    /// Returns true if the kernel negotiated `InitFlags::FUSE_OVER_IO_URING` during `Session::new`.
    #[cfg(target_os = "linux")]
    pub fn negotiated_uring(&self) -> bool {
        self.negotiated.contains(InitFlags::FUSE_OVER_IO_URING)
    }

    /// Register a callback invoked once if a runtime FUSE-over-`io_uring` queue fails unexpectedly
    /// or panics after startup (allowing connection-specific abort without pathname unmounting).
    #[cfg(target_os = "linux")]
    pub fn set_uring_fatal_handler(&mut self, handler: Arc<dyn Fn() + Send + Sync>) {
        self.on_uring_fatal = Some(FatalHandler(handler));
    }

    /// Run the session loop in a background thread. If the returned handle is dropped,
    /// the filesystem is unmounted and the session is waited for, so that
    /// `Filesystem::destroy` has run when drop returns - except in the cases documented
    /// on [`BackgroundSession`], where the session thread is detached instead.
    pub fn spawn(self) -> io::Result<BackgroundSession> {
        self.spawn_checked().map_err(|(err, _)| err)
    }

    /// Like [`Self::spawn`], but on failure also reports whether the mount was verified detached
    /// (`true`) so callers only retry a fallback transport when cleanup succeeded.
    pub fn spawn_checked(mut self) -> Result<BackgroundSession, (io::Error, bool)> {
        let sender = self.ch.sender();
        let fuse_device = self.ch.device();
        let kernel_capabilities = self.kernel_capabilities;
        let kernel_abi = self.proto_version;
        // The mount goes with the handle, still shared with the session's unmounters. The
        // session thread keeps none, so that it does not unmount when the session ends
        let mount = std::mem::replace(&mut self.mount.mount, Arc::new(Mutex::new(None)));
        let mounted = mount.lock().is_some();
        let id = NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed);
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<io::Result<()>>();
        let guard = match thread::Builder::new()
            .name("fuser-bg".to_string())
            .spawn(move || {
                CURRENT_SESSION.set(id);
                self.run_with_ready(Some(ready_tx))
            }) {
            Ok(g) => g,
            Err(err) => {
                let detached = match mount.lock().take().map(|m| m.umount(Unmount::Final)) {
                    None => true,
                    Some(Ok(())) => crate::mnt::connection_ended(&fuse_device, UNMOUNT_WAIT),
                    Some(Err(_)) => false,
                };
                return Err((err, detached));
            }
        };
        let session = BackgroundSession {
            id,
            guard: Some(guard),
            sender,
            fuse_device,
            mount,
            mounted,
            kernel_capabilities,
            kernel_abi,
        };
        // Wait for event loops (and any FUSE-over-io_uring queues) to finish setup before
        // returning; if setup fails, unmount and verify cleanup succeeded instead of hiding a
        // still-mounted path.
        match ready_rx.recv() {
            Ok(Ok(())) => {}
            Ok(Err(err)) => {
                if let Err(cleanup_err) = session.umount_and_join_checked() {
                    return Err((
                        io::Error::other(format!(
                            "{err}; FUSE mount cleanup also failed: {cleanup_err}"
                        )),
                        false,
                    ));
                }
                return Err((err, true));
            }
            Err(_) => {
                return Err(match session.umount_and_join_checked() {
                    Ok(Err(err)) => (err, true),
                    Ok(Ok(())) => (io::Error::other("FUSE session exited before ready"), true),
                    Err(cleanup_err) => (
                        io::Error::other(format!(
                            "FUSE session exited before ready; FUSE mount cleanup also failed: {cleanup_err}"
                        )),
                        false,
                    ),
                });
            }
        }
        // A mount that completes in the background must be done before the caller uses it.
        // If it fails, dropping the session unmounts what there is and waits for it to end
        let wait_res = session.mount.lock().as_ref().map(|m| m.wait_mounted());
        if let Some(Err(err)) = wait_res {
            let detached = session.umount_and_join_checked().is_ok();
            return Err((err, detached));
        }
        Ok(session)
    }

    /// Run the session loop that receives kernel requests and dispatches them to method
    /// calls into the filesystem, and return when the session ends.
    ///
    /// [`Config::n_threads`](crate::Config::n_threads) event loops run this, each on its own
    /// thread with its own request buffer, so filesystem methods may be called concurrently.
    /// With one thread, the default, requests are dispatched one at a time, but a method may
    /// still reply later from a thread of its own. More than one thread is supported on
    /// Linux and macOS.
    /// # Errors
    /// Returns any final error when the session comes to an end.
    pub fn run(self) -> io::Result<()> {
        self.run_with_ready(None)
    }

    fn run_with_ready(
        self,
        ready_tx: Option<std::sync::mpsc::Sender<io::Result<()>>>,
    ) -> io::Result<()> {
        let Session {
            filesystem,
            ch,
            // Not unmounted until this returns
            mount,
            allowed,
            session_owner,
            proto_version,
            negotiated,
            kernel_capabilities,
            config,
            #[cfg(target_os = "linux")]
            on_uring_fatal,
        } = self;

        let n_threads = config.n_threads.unwrap_or(1);

        if !cfg!(any(target_os = "linux", target_os = "macos")) && n_threads != 1 {
            // TODO: check whether it works on the BSDs and enable if it works.
            return Err(io::Error::other(
                "n_threads != 1 is only supported on Linux and macOS",
            ));
        }

        let Some(n_threads_minus_one) = n_threads.checked_sub(1) else {
            return Err(io::Error::other("n_threads"));
        };

        let filesystem = Arc::new(filesystem);

        let mut channels = Vec::with_capacity(n_threads);

        for _ in 0..n_threads_minus_one {
            if config.clone_fd {
                #[cfg(target_os = "linux")]
                {
                    channels.push(ch.clone_fd()?);
                    continue;
                }
                #[cfg(not(target_os = "linux"))]
                {
                    return Err(io::Error::other("clone_fd is only supported on Linux"));
                }
            } else {
                channels.push(ch.clone());
            }
        }
        channels.push(ch);

        let clone_io_err = |err: &io::Error| {
            err.raw_os_error().map_or_else(
                || io::Error::new(err.kind(), err.to_string()),
                io::Error::from_raw_os_error,
            )
        };

        let mut threads = Vec::with_capacity(n_threads);
        let session_id = CURRENT_SESSION.get();
        #[cfg(target_os = "linux")]
        let uring_negotiated = negotiated.contains(InitFlags::FUSE_OVER_IO_URING);
        #[cfg(target_os = "linux")]
        let uring_payload = if uring_negotiated {
            if config.uring_payload == 0 {
                let err = io::Error::other(
                    "FUSE_OVER_IO_URING negotiated with Config::uring_payload == 0",
                );
                drop(channels);
                if let Some(tx) = ready_tx {
                    let _ = tx.send(Err(clone_io_err(&err)));
                }
                let _ = mount.umount();
                return Err(err);
            }
            config.uring_payload
        } else {
            0
        };
        #[cfg(target_os = "linux")]
        let uring_count = if uring_payload > 0 {
            match crate::uring::possible_cpu_count() {
                Some(count) => count,
                None => {
                    let err = io::Error::other(
                        "cannot determine possible CPUs for FUSE io_uring (/sys/devices/system/cpu/possible)",
                    );
                    drop(channels);
                    if let Some(tx) = ready_tx {
                        let _ = tx.send(Err(clone_io_err(&err)));
                    }
                    let _ = mount.umount();
                    return Err(err);
                }
            }
        } else {
            0
        };
        #[cfg(not(target_os = "linux"))]
        let uring_count = 0usize;
        let in_flight = Arc::new(InFlight::new(
            channels
                .iter()
                .map(Channel::sender)
                .chain((0..uring_count).map(|_| channels[0].sender())),
        ));

        // layr patch: ring threads of FUSE over io_uring, when negotiated (`Config::uring_payload`).
        #[cfg(target_os = "linux")]
        let uring_threads = if uring_count > 0 {
            match crate::uring::spawn(
                filesystem.clone(),
                channels[0].device(),
                allowed,
                session_owner,
                negotiated,
                kernel_capabilities,
                proto_version,
                in_flight.clone(),
                n_threads,
                session_id,
                uring_payload,
                uring_count,
                on_uring_fatal.map(|h| h.0),
            ) {
                Ok(t) => t,
                Err(err) => {
                    // Release BOTH `in_flight` (which holds `ChannelSender`/`Arc<DevFuse>` clones
                    // for every cloned FD) and `channels` BEFORE signaling `Session::spawn` so
                    // `fusermount3` has free descriptors even under tight `RLIMIT_NOFILE`.
                    in_flight.end();
                    drop(in_flight);
                    drop(channels);
                    if let Some(tx) = ready_tx {
                        let _ = tx.send(Err(clone_io_err(&err)));
                    }
                    let _ = mount.umount();
                    filesystem.destroy();
                    return Err(err);
                }
            }
        } else {
            Vec::new()
        };

        let mut ch_iter = channels.into_iter().enumerate();
        while let Some((i, ch)) = ch_iter.next() {
            let thread_name = format!("fuser-{i}");
            let event_loop = SessionEventLoop {
                thread_name: thread_name.clone(),
                filesystem: filesystem.clone(),
                ch,
                allowed,
                session_owner,
                negotiated,
                kernel_capabilities,
                kernel_abi: proto_version,
                in_flight: in_flight.clone(),
                index: i,
            };
            match thread::Builder::new().name(thread_name).spawn(move || {
                CURRENT_SESSION.set(session_id);
                event_loop.event_loop()
            }) {
                Ok(t) => threads.push(t),
                Err(err) => {
                    drop(ch_iter);
                    if let Some(tx) = ready_tx {
                        let _ = tx.send(Err(clone_io_err(&err)));
                    }
                    let _ = mount.umount();
                    #[cfg(target_os = "linux")]
                    for t in uring_threads {
                        let _ = t.join();
                    }
                    for t in threads {
                        let _ = t.join();
                    }
                    in_flight.end();
                    filesystem.destroy();
                    return Err(err);
                }
            }
        }
        if let Some(tx) = ready_tx {
            let _ = tx.send(Ok(()));
        }

        let mut reply: io::Result<()> = Ok(());
        #[cfg(target_os = "linux")]
        for t in uring_threads {
            let res = match t.join() {
                Ok(res) => res,
                Err(_) => Err(io::Error::other("io_uring queue thread panicked")),
            };
            if let Err(e) = res {
                if reply.is_ok() {
                    reply = Err(e);
                }
            }
        }
        for thread in threads {
            let res = match thread.join() {
                Ok(res) => res,
                Err(_) => Err(io::Error::other("event loop thread panicked")),
            };
            if let Err(e) = res {
                if reply.is_ok() {
                    reply = Err(e);
                }
            }
        }

        // No interrupt is passed on to the filesystem any longer, nor holds on to it
        in_flight.end();
        // Unless FUSE_DESTROY already did. The filesystem itself is dropped with the last
        // reference to it, normally here
        filesystem.destroy();

        // A mount that completes in the background ends the session when it fails. Why it
        // failed is then what to report, rather than the end of the connection that the
        // event loop saw
        let mounted = match &*mount.mount.lock() {
            Some(mount) => mount.outcome(),
            None => Ok(()),
        };
        mounted.and(reply)
    }

    fn handshake(&mut self) -> io::Result<()> {
        let mut buf = FuseReadBuf::new();
        let buf = buf.as_mut();

        loop {
            // Read the init request from the kernel
            let size = match self.ch.receive_retrying(buf) {
                Ok(size) => size,
                Err(nix::errno::Errno::ENODEV | nix::errno::Errno::ECONNABORTED) => {
                    return Err(io::Error::new(
                        io::ErrorKind::NotConnected,
                        "FUSE device disconnected during handshake",
                    ));
                }
                Err(err) => return Err(err.into()),
            };

            // Parse the request
            let request = match ll::AnyRequest::try_from(&buf[..size]) {
                Ok(request) => request,
                Err(err) => {
                    error!("{err}");
                    return Err(io::Error::new(io::ErrorKind::InvalidData, err.to_string()));
                }
            };

            // Extract the init operation
            let op = match request.operation() {
                Ok(op) => op,
                Err(_) => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "Failed to parse FUSE operation",
                    ));
                }
            };

            let init = match op {
                ll::Operation::Init(init) => init,
                _ => {
                    error!("Received non-init FUSE operation before init: {}", request);
                    // Send error response and return error - non-init during handshake is invalid
                    <ReplyRaw as Reply>::new(
                        request.unique(),
                        ReplySender::Channel(self.ch.sender()),
                    )
                    .send_ll(&ResponseErrno(ll::Errno::EIO));
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "Received non-init FUSE operation during handshake",
                    ));
                }
            };

            let v = init.version();
            if v.0 > abi::FUSE_KERNEL_VERSION {
                // Kernel has a newer major version than we support.
                // Send our version and wait for a second INIT request with a compatible version.
                debug!(
                    "INIT: Kernel version {} > our version {}, sending our version and waiting for next init",
                    v.0,
                    abi::FUSE_KERNEL_VERSION
                );
                let response = init.reply_version_only();
                <ReplyRaw as Reply>::new(request.unique(), ReplySender::Channel(self.ch.sender()))
                    .send_ll(&response);
                continue;
            }

            // We don't support ABI versions before 7.6
            if v < Version(7, 6) {
                error!("Unsupported FUSE ABI version {v}");
                <ReplyRaw as Reply>::new(request.unique(), ReplySender::Channel(self.ch.sender()))
                    .send_ll(&ResponseErrno(ll::Errno::EPROTO));
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    format!("Unsupported FUSE ABI version {v}"),
                ));
            }

            let mut config = KernelConfig::new(
                init.capabilities(),
                init.max_readahead(),
                v,
                self.config
                    .mount_options
                    .contains(&MountOption::DefaultPermissions),
                self.allowed,
            );

            // Call filesystem init method and give it a chance to return an error
            let Some(filesystem) = &mut self.filesystem.fs else {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Bug: filesystem must be initialized during handshake",
                ));
            };
            let res = filesystem.init(Request::ref_cast(request.header()), &mut config);
            if let Err(error) = res {
                let errno = Errno::from_i32(error.raw_os_error().unwrap_or(0));
                <ReplyRaw as Reply>::new(request.unique(), ReplySender::Channel(self.ch.sender()))
                    .send_ll(&ResponseErrno(errno));
                return Err(error);
            }

            // Remember the ABI version supported by kernel and mark the session initialized.
            self.proto_version = Some(v);
            self.negotiated = init.capabilities() & config.requested;
            self.kernel_capabilities = init.capabilities();

            // Log capability status for debugging
            for bit in 0..64 {
                let bitflags = InitFlags::from_bits_retain(1 << bit);
                #[cfg(not(target_os = "macos"))]
                if bitflags == InitFlags::FUSE_INIT_EXT {
                    continue;
                }
                let bitflag_is_known = InitFlags::all().contains(bitflags);
                let kernel_supports = init.capabilities().contains(bitflags);
                let we_requested = config.requested.contains(bitflags);
                let name = if let Some((name, _)) = bitflags.iter_names().next() {
                    Cow::Borrowed(name)
                } else {
                    Cow::Owned(format!("(1 << {bit})"))
                };
                if we_requested && kernel_supports {
                    debug!("capability {name} enabled")
                } else if we_requested {
                    debug!("capability {name} not supported by kernel")
                } else if kernel_supports {
                    debug!("capability {name} not requested by client")
                } else if bitflag_is_known {
                    debug!("capability {name} not supported nor requested")
                }
            }

            // Reply with our desired version and settings.
            debug!(
                "INIT response: ABI {}.{}, flags {:#x}, max readahead {}, max write {}",
                abi::FUSE_KERNEL_VERSION,
                abi::FUSE_KERNEL_MINOR_VERSION,
                init.capabilities() & config.requested,
                config.max_readahead,
                config.max_write
            );

            let response = init.reply(&config);
            <ReplyRaw as Reply>::new(request.unique(), ReplySender::Channel(self.ch.sender()))
                .send_ll(&response);

            return Ok(());
        }
    }

    /// Unmount the filesystem
    ///
    /// # Errors
    /// The unmount's error if it failed: see [`SessionUnmounter::unmount()`].
    pub fn unmount(&mut self) -> io::Result<()> {
        self.mount.umount()
    }

    /// Returns a thread-safe object that can be used to unmount the Filesystem, here or once
    /// spawned: unmounting ends the session
    pub fn unmount_callable(&mut self) -> SessionUnmounter {
        SessionUnmounter {
            mount: self.mount.mount.clone(),
        }
    }

    /// Returns an object that can be used to send notifications to the kernel
    pub fn notifier(&self) -> Notifier {
        Notifier::new(
            self.ch.sender(),
            self.kernel_capabilities,
            self.proto_version,
        )
    }
}

#[derive(Debug)]
/// A thread-safe object that can be used to unmount a Filesystem
pub struct SessionUnmounter {
    mount: Arc<Mutex<Option<Mount>>>,
}

impl SessionUnmounter {
    /// Unmount the filesystem
    ///
    /// # Errors
    /// The unmount's error if it failed, as it does with `EBUSY` for a filesystem in use
    /// where unmounting is eager, as on macOS and the BSDs. The filesystem is then still
    /// mounted and served, and this can be called again. On macOS, what is still mounted
    /// when the session ends or is dropped is unmounted by force.
    pub fn unmount(&mut self) -> io::Result<()> {
        try_umount(&self.mount)
    }
}

pub(crate) struct SessionEventLoop<FS: Filesystem> {
    /// Cache thread name for faster `debug!`.
    pub(crate) thread_name: String,
    pub(crate) ch: Channel,
    pub(crate) filesystem: Arc<FilesystemHolder<FS>>,
    pub(crate) allowed: SessionACL,
    pub(crate) session_owner: Uid,
    pub(crate) negotiated: InitFlags,
    pub(crate) kernel_capabilities: InitFlags,
    pub(crate) kernel_abi: Option<Version>,
    /// The requests being handled, shared by the session's event loops
    pub(crate) in_flight: Arc<InFlight>,
    /// Which of them this is, as `in_flight` knows them
    pub(crate) index: usize,
}

impl<FS: Filesystem> SessionEventLoop<FS> {
    fn event_loop(&self) -> io::Result<()> {
        // Buffer for receiving requests from the kernel. Only one is allocated and
        // it is reused immediately after dispatching to conserve memory and allocations.
        let mut buf = FuseReadBuf::new();
        let buf = buf.as_mut();
        loop {
            // Read the next request from the given channel to kernel driver
            // The kernel driver makes sure that we get exactly one request per read
            match self.ch.receive_retrying(buf) {
                Ok(size) => {
                    match RequestWithSender::new(self.ch.sender(), &buf[..size], self.negotiated) {
                        // Dispatch request
                        Some(req) => {
                            if let Ok(Operation::Destroy(_)) = req.request.operation() {
                                // As libfuse does, finish destroy() before replying: the
                                // kernel completes umount once it has the reply, and on a
                                // fuseblk mount releases the block device with it. The reply
                                // exists first, so that a panic in destroy() still sends EIO
                                // rather than leaving umount waiting
                                let reply: ReplyEmpty = req.reply();
                                self.filesystem.destroy();
                                reply.ok();
                                return Ok(());
                            } else {
                                req.dispatch(self)
                            }
                        }
                        // Quit loop on illegal request
                        None => {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                "Invalid request",
                            ));
                        }
                    }
                }
                // The kernel returns ENODEV when the filesystem was unmounted, or
                // ECONNABORTED when the connection was aborted with FUSE_ABORT_ERROR
                // negotiated. Either way the connection is gone: a normal end of the
                // session, not an operation failure (issue #212)
                Err(nix::errno::Errno::ENODEV | nix::errno::Errno::ECONNABORTED) => return Ok(()),
                Err(err) => return Err(err.into()),
            }
        }
    }
}

/// The background session data structure
///
/// Dropping this unmounts the filesystem and blocks until the session has ended,
/// which guarantees that `Filesystem::destroy` has run when drop returns. The
/// session's own threads, which run the filesystem callbacks and `destroy`, cannot
/// wait for it to end: dropped there, it unmounts and leaves the session to end on
/// its own, and `join` and `umount_and_join` return an error. Waiting can still
/// deadlock if the dropping thread holds something `destroy` or a callback in
/// progress needs, such as a lock. For a session created via
/// `Session::from_fd` there is no mount to remove, so dropping cannot end the
/// session and leaves its thread detached; end the session externally and use
/// `join` to wait for it instead. The thread is likewise left detached, with a
/// warning, rather than waiting for a session that may never end when the
/// unmount fails, or when the kernel connection is still alive a few seconds
/// after a successful unmount request (e.g. a lazily unmounted filesystem that
/// is still in use, or an unmount helper that failed without reporting it).
///
/// On macOS a filesystem cannot be unmounted lazily. One that is still in use
/// when this is dropped is unmounted by force, which fails whatever its users
/// do from then on. Not on one of the session's own threads, which a forced
/// unmount could wait for: dropped there, a filesystem in use stays mounted.
#[derive(Debug)]
pub struct BackgroundSession {
    /// Which spawned session this is, as recorded in `CURRENT_SESSION`
    id: u64,
    /// Thread guard of the background session. None once joined.
    guard: Option<JoinHandle<io::Result<()>>>,
    /// Object for creating Notifiers for client use
    sender: ChannelSender,
    /// The FUSE device fd of the session's kernel connection
    fuse_device: Arc<DevFuse>,
    /// Ensures the filesystem is unmounted when the session ends. Shared with the session's
    /// `SessionUnmounter`s, which may unmount it first
    mount: Arc<Mutex<Option<Mount>>>,
    /// Whether the session was mounted when it was spawned, rather than created with
    /// `Session::from_fd`: then unmounting ends it, whoever unmounts
    mounted: bool,
    /// Everything the kernel advertised during init, for notifications whose support
    /// depends on it
    kernel_capabilities: InitFlags,
    /// The ABI version agreed during init, for notifications with no capability bit
    kernel_abi: Option<Version>,
}

/// How long teardown waits for the kernel connection to end after a successful
/// unmount request, before giving up on joining the session thread. The
/// connection can end asynchronously (auto_unmount, kernel teardown), but a few
/// seconds only pass without it ending when the session cannot be waited for,
/// e.g. a lazily unmounted filesystem still in use
const UNMOUNT_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

impl BackgroundSession {
    /// Release the mount handle without invoking `umount` (layr patch: call only after
    /// verifying the mount point was already detached, so `Drop` never touches a new mount).
    pub fn disarm_mount(&mut self) {
        if let Some(mut mount) = self.mount.lock().take() {
            mount.disarm();
        }
        self.mounted = false;
    }

    pub(crate) fn umount_and_join_checked(mut self) -> Result<io::Result<()>, io::Error> {
        if self.mounted {
            // Unless a SessionUnmounter got there first
            let mount = self.mount.lock().take();
            if let Some(Err(err)) = mount.map(|mount| mount.umount(self.last_unmount())) {
                // The filesystem is still mounted and the session still running,
                // so joining would block indefinitely; leave the thread detached,
                // as before
                self.guard.take();
                return Err(err);
            }
            // On one of the session's own threads the connection cannot end before this
            // returns, which is reported below rather than waited out
            if !self.on_session_thread()
                && !crate::mnt::connection_ended(&self.fuse_device, UNMOUNT_WAIT)
            {
                // Lazily detached but still in use, which can last indefinitely (a
                // shell's working directory, say). An eager unmount would have failed
                // with EBUSY here, so report the same
                warn!("FUSE connection still alive after unmount; detaching session thread");
                self.guard.take();
                return Err(io::Error::from_raw_os_error(libc::EBUSY));
            }
        }
        if self.on_session_thread() {
            // Unmounted, so the session ends once this callback returns
            self.guard.take();
            return Err(Self::own_thread_error());
        }
        Ok(self.join_impl())
    }

    /// Unmount the filesystem and join the background thread, returning the
    /// session result. `Filesystem::destroy` has run when this returns `Ok`.
    ///
    /// # Errors
    /// Besides the session's own result: the unmount's error if it failed, and
    /// `EBUSY` if the filesystem is still in use a few seconds after a lazy unmount
    /// detached it. Either way the session thread is left detached, as waiting for
    /// it could block indefinitely; a detached filesystem's session ends once it is
    /// no longer in use. On macOS a filesystem in use is unmounted by force instead,
    /// as when the session is dropped.
    pub fn umount_and_join(self) -> io::Result<()> {
        self.umount_and_join_checked()?
    }

    /// Returns an object that can be used to send notifications to the kernel
    pub fn notifier(&self) -> Notifier {
        Notifier::new(
            self.sender.clone(),
            self.kernel_capabilities,
            self.kernel_abi,
        )
    }

    /// Wait up to `timeout` for the kernel FUSE connection to end before joining.
    pub fn connection_ended(&self, timeout: std::time::Duration) -> bool {
        crate::mnt::connection_ended(&self.fuse_device, timeout)
    }

    /// Join the filesystem thread without unmounting first: blocks until
    /// something else ends the session, e.g. an external unmount.
    pub fn join(mut self) -> io::Result<()> {
        if self.on_session_thread() {
            self.guard.take();
            return Err(Self::own_thread_error());
        }
        self.join_impl()
    }

    /// Whether the current thread is one of this session's own, which the session
    /// cannot end without: joining it from here would wait on itself
    fn on_session_thread(&self) -> bool {
        CURRENT_SESSION.get() == self.id
    }

    /// How the mount is unmounted when it is given up. Not by force on one of the session's
    /// own threads: where an orderly unmount fails, a forced one may ask something of the
    /// filesystem, which this thread would be the one to answer
    fn last_unmount(&self) -> Unmount {
        if self.on_session_thread() {
            Unmount::Orderly
        } else {
            Unmount::Final
        }
    }

    fn own_thread_error() -> io::Error {
        io::Error::new(
            io::ErrorKind::Deadlock,
            "cannot wait for a FUSE session from one of its own threads",
        )
    }

    fn join_impl(&mut self) -> io::Result<()> {
        let Some(guard) = self.guard.take() else {
            return Ok(());
        };
        guard
            .join()
            .map_err(|_panic: Box<dyn std::any::Any + Send>| {
                io::Error::new(
                    io::ErrorKind::Other,
                    "filesystem background thread panicked",
                )
            })?
    }
}

impl Drop for BackgroundSession {
    fn drop(&mut self) {
        // Unmount and wait for the session to end, so that Filesystem::destroy
        // has run by the time drop returns (issues #239 and #411). Without the
        // join, the process could exit before the detached session thread got
        // around to calling destroy
        if !self.mounted {
            // No mount to remove (Session::from_fd): nothing here can end the
            // session, so joining could block forever; leave the thread detached
            return;
        }
        // Unless a SessionUnmounter got there first
        let mount = self.mount.lock().take();
        if let Some(Err(err)) = mount.map(|mount| mount.umount(self.last_unmount())) {
            // Still mounted, so the session is still running and joining would
            // block indefinitely
            warn!("Failed to unmount filesystem during drop: {err}");
            return;
        }
        if self.guard.is_none() {
            // Joined already, or left detached by umount_and_join or join
            return;
        }
        if self.on_session_thread() {
            // Waiting here would wait on this very thread, so the session is left to
            // end once the callback returns
            warn!("BackgroundSession dropped on one of its own threads; not waiting for it");
            return;
        }
        // The connection can end asynchronously (e.g. auto_unmount), and some
        // unmount helpers cannot report failures. Wait boundedly, and if the
        // session lives on, detach rather than block indefinitely
        if !crate::mnt::connection_ended(&self.fuse_device, UNMOUNT_WAIT) {
            warn!("FUSE connection still alive after unmount; detaching session thread");
            return;
        }
        if let Err(err) = self.join_impl() {
            warn!("Session ended with an error during drop: {err}");
        }
    }
}
