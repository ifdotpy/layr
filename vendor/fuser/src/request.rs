//! Filesystem operation request
//!
//! A request represents information about a filesystem operation the kernel driver wants us to
//! perform.

use std::cell::RefCell;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::sync::Arc;

use log::debug;
use log::error;

use crate::FallocateFlags;
use crate::Filesystem;
use crate::Forget;
use crate::LockType;
use crate::Mode;
use crate::OpenFlags;
use crate::Owner;
use crate::PollFlags;
use crate::PollNotifier;
use crate::Request;
use crate::SecurityContext;
use crate::SetAttr;
use crate::Whence;
use crate::XattrFlags;
use crate::channel::ChannelSender;
use crate::interrupt;
use crate::interrupt::Begun;
use crate::interrupt::Interrupted;
use crate::interrupt::LoopRequests;
use crate::ll;
use crate::ll::Errno;
use crate::ll::ResponseData;
use crate::ll::ResponseErrno;
use crate::ll::flags::init_flags::InitFlags;
use crate::ll::fuse_abi::FUSE_SETXATTR_ACL_KILL_SGID;
use crate::ll::fuse_abi::fuse_in_header;
use crate::ll::request::RequestError;
use crate::mode::file_type_of;
use crate::reply::Reply;
use crate::reply::ReplyCopyFileRange;
use crate::reply::ReplyDirectory;
use crate::reply::ReplyDirectoryPlus;
use crate::reply::ReplyRaw;
use crate::reply::ReplySender;
use crate::session::SessionACL;
use crate::session::SessionEventLoop;

/// The longest copy that a `FUSE_COPY_FILE_RANGE` request is passed on for. Its reply counts
/// the bytes copied in 32 bits, and an older kernel may ask for more than that, so a copy is cut
/// down for no more to be copied than the caller is told of. Newer kernels cut the length to
/// this themselves: the largest multiple of the page size that the reply can hold
fn max_32_bit_copy_len() -> u64 {
    u64::from(u32::MAX) & !(crate::page_size() as u64 - 1)
}

/// Request data structure
#[derive(Debug)]
pub(crate) struct RequestWithSender<'a> {
    /// Channel sender for sending the reply
    ch: ChannelSender,
    /// Parsed request
    pub(crate) request: ll::AnyRequest<'a>,
    /// The header as the filesystem sees it, where that differs from the one on the wire.
    ///
    /// An idmapped mount has no caller ids to report. The kernel already leaves them out of
    /// most requests; the ones it does send ids for are sending the owner for an inode they
    /// create, which is those ids mapped through the mount and so not the caller's. Reporting
    /// them as the caller's would invite a filesystem to decide policy against a mapped id -
    /// letting an idmapping that lands on uid 0 pass a check for root. They reach the
    /// filesystem as an `Owner` argument instead, and the caller reads as unknown here
    masked_header: Option<fuse_in_header>,
    /// The requests that its event loop is handling, once this one is among them, for its
    /// reply to take it out
    tracked: RefCell<Option<Arc<LoopRequests>>>,
}

impl<'a> RequestWithSender<'a> {
    /// Create a new request from the given data
    pub(crate) fn new(
        ch: ChannelSender,
        data: &'a [u8],
        negotiated: InitFlags,
    ) -> Option<RequestWithSender<'a>> {
        let mut request = match ll::AnyRequest::try_from(data) {
            Ok(request) => request,
            Err(err) => {
                error!("{err}");
                return None;
            }
        };
        request.set_negotiated(negotiated);

        // macFUSE has no FUSE_ALLOW_IDMAP
        #[cfg(target_os = "macos")]
        let idmapped = false;
        #[cfg(not(target_os = "macos"))]
        let idmapped = negotiated.contains(InitFlags::FUSE_ALLOW_IDMAP);
        let masked_header = idmapped.then(|| fuse_in_header {
            uid: crate::FUSE_INVALID_UIDGID,
            gid: crate::FUSE_INVALID_UIDGID,
            ..request.header().clone()
        });

        Some(Self {
            ch,
            request,
            masked_header,
            tracked: RefCell::new(None),
        })
    }

    /// Dispatch request to the given filesystem.
    /// This calls the appropriate filesystem operation method for the
    /// request and sends back the returned reply to the kernel
    pub(crate) fn dispatch<FS: Filesystem>(&self, se: &SessionEventLoop<FS>) {
        // As soon as it can be: the kernel may send an interrupt of it once it was read
        let _dispatching = se.in_flight.dispatching(se.index, self.request.unique().0);
        debug!("{} thread={}", self.request, se.thread_name);
        let operation = self.request.operation();
        if let Ok(ll::Operation::Interrupt(x)) = &operation {
            self.interrupt(se, x.unique());
            return;
        }
        // Forgets take no answer, and so are never interrupted
        let answered = !matches!(
            operation,
            Ok(ll::Operation::Forget(_) | ll::Operation::BatchForget(_))
        );
        let Some(_dispatching) = se.filesystem.begin_dispatch() else {
            // destroy() has been called. As libfuse does, refuse whatever the kernel still
            // sends before the connection ends
            debug!("{} after destroy(), not dispatched", self.request);
            if answered {
                self.reply::<ReplyRaw>().send_ll(&ResponseErrno(Errno::EIO));
            }
            return;
        };
        let unique = self.request.unique().0;
        let tracked = answered
            && match se.in_flight.begin(se.index, unique) {
                Begun::Untracked => false,
                Begun::Tracked => true,
                Begun::StartThread => {
                    interrupt::start_thread(&se.in_flight, &se.filesystem);
                    true
                }
            };
        if tracked {
            *self.tracked.borrow_mut() = Some(se.in_flight.requests(se.index).clone());
        }
        match self.dispatch_req(se, operation) {
            Ok(Some(resp)) => self.reply::<ReplyRaw>().send_ll(&resp),
            Ok(None) => {
                debug_assert!(
                    !tracked || self.tracked.borrow().is_none(),
                    "{} was passed to its handler without a reply that untracks it",
                    self.request
                );
                // An interrupt that came before the handler had recorded the request is passed
                // on again, now that it has had the chance
                let returned = tracked.then(|| se.in_flight.returned(se.index, unique));
                if let Some(interrupt) = returned.flatten() {
                    let target = ll::RequestId(unique);
                    interrupt::pass_on(&se.in_flight, &se.filesystem, se.index, &interrupt, target);
                }
            }
            Err(errno) => self.reply::<ReplyRaw>().send_ll(&ResponseErrno(errno)),
        }
    }

    /// `FUSE_INTERRUPT` of the request `target`. It takes no answer unless it is `ENOSYS`, as the
    /// kernel would send an interrupt answered `EAGAIN` again at once
    fn interrupt<FS: Filesystem>(&self, se: &SessionEventLoop<FS>, target: ll::RequestId) {
        // As the filesystem sees it
        let interrupt = self.masked_header.as_ref().unwrap_or(self.request.header());
        match se.in_flight.interrupted(interrupt, target.0, &self.ch) {
            Interrupted::PassOn(index) => {
                interrupt::pass_on(&se.in_flight, &se.filesystem, index, interrupt, target);
            }
            Interrupted::Held => debug!("{} held until its request is handled", self.request),
            Interrupted::Unsupported(sender) => {
                // Not once destroy() has been called
                if se.filesystem.begin_interrupt().is_some() {
                    interrupt::answer_enosys(&se.in_flight, sender, interrupt.unique);
                }
            }
        }
    }

    fn dispatch_req<FS: Filesystem>(
        &self,
        se: &SessionEventLoop<FS>,
        operation: Result<ll::Operation<'a>, RequestError>,
    ) -> Result<Option<ResponseData>, Errno> {
        let op = operation.map_err(|_| Errno::ENOSYS)?;
        // Implement allow_root & access check for auto_unmount
        if (se.allowed == SessionACL::RootAndOwner
            && self.request.uid() != se.session_owner
            && !self.request.uid().is_root())
            || (se.allowed == SessionACL::Owner && self.request.uid() != se.session_owner)
        {
            {
                match op {
                    // What the kernel sends with no caller ids, or with those of whoever
                    // else has the mount, as with sync(2)
                    ll::Operation::Init(_)
                    | ll::Operation::Destroy(_)
                    | ll::Operation::Interrupt(_)
                    | ll::Operation::BatchForget(_)
                    | ll::Operation::Forget(_)
                    | ll::Operation::SyncFs(_) => {}
                    // Requests on a handle that is already open, sent for whichever process
                    // has it, as one that inherited it: the open was checked
                    ll::Operation::Read(_)
                    | ll::Operation::ReadDir(_)
                    | ll::Operation::ReadDirPlus(_)
                    | ll::Operation::Write(_)
                    | ll::Operation::Flush(_)
                    | ll::Operation::FSync(_)
                    | ll::Operation::FSyncDir(_)
                    | ll::Operation::Release(_)
                    | ll::Operation::ReleaseDir(_)
                    | ll::Operation::Lseek(_)
                    | ll::Operation::GetLk(_)
                    | ll::Operation::SetLk(_)
                    | ll::Operation::FAllocate(_)
                    | ll::Operation::CopyFileRange(_)
                    | ll::Operation::IoCtl(_)
                    | ll::Operation::Poll(_) => {}
                    _ => {
                        debug!(
                            "{} refused: uid {} is not allowed by SessionACL::{:?}",
                            self.request,
                            self.request.uid(),
                            se.allowed
                        );
                        return Err(Errno::EACCES);
                    }
                }
            }
        }

        let Some(filesystem) = &se.filesystem.fs else {
            // This is handled before dispatch call.
            error!("bug: filesystem must be initialized in dispatch_req");
            return Err(Errno::EIO);
        };

        match op {
            // Filesystem initialization - should not happen after handshake completed
            ll::Operation::Init(_) => {
                error!("Unexpected FUSE_INIT after handshake completed");
                return Err(Errno::EIO);
            }
            ll::Operation::Destroy(_x) => {
                // This is handled before dispatch call.
                return Err(Errno::EIO);
            }

            ll::Operation::Interrupt(_) => {
                // Handled by dispatch()
                return Ok(None);
            }

            ll::Operation::Lookup(x) => {
                filesystem.lookup(
                    self.request_header(),
                    self.request.nodeid(),
                    x.name().as_ref(),
                    self.reply(),
                );
            }
            ll::Operation::Forget(x) => {
                filesystem.forget(self.request_header(), self.request.nodeid(), x.nlookup()); // no reply
            }
            ll::Operation::GetAttr(_attr) => {
                filesystem.getattr(
                    self.request_header(),
                    self.request.nodeid(),
                    _attr.file_handle(),
                    self.reply(),
                );
            }
            ll::Operation::SetAttr(x) => {
                let changes = SetAttr {
                    mode: x.mode().map(Mode::permissions_of),
                    uid: x.uid(),
                    gid: x.gid(),
                    size: x.size(),
                    atime: x.atime(),
                    mtime: x.mtime(),
                    ctime: x.ctime(),
                    crtime: x.crtime(),
                    chgtime: x.chgtime(),
                    bkuptime: x.bkuptime(),
                    flags: x.flags(),
                };
                filesystem.setattr(
                    self.request_header(),
                    self.request.nodeid(),
                    changes,
                    x.file_handle(),
                    x.kill_suid_gid(),
                    self.reply(),
                );
            }
            ll::Operation::ReadLink(_) => {
                filesystem.readlink(self.request_header(), self.request.nodeid(), self.reply());
            }
            ll::Operation::MkNod(x) => {
                let kind = file_type_of(x.mode()).ok_or(Errno::EINVAL)?;
                filesystem.mknod(
                    self.request_header(),
                    self.request.nodeid(),
                    x.name().as_ref(),
                    kind,
                    Mode::permissions_of(x.mode()),
                    Mode::permissions_of(x.umask()),
                    x.rdev(),
                    self.owner(),
                    &self.security_contexts(),
                    self.reply(),
                );
            }
            ll::Operation::MkDir(x) => {
                filesystem.mkdir(
                    self.request_header(),
                    self.request.nodeid(),
                    x.name().as_ref(),
                    Mode::permissions_of(x.mode()),
                    Mode::permissions_of(x.umask()),
                    self.owner(),
                    &self.security_contexts(),
                    self.reply(),
                );
            }
            ll::Operation::Unlink(x) => {
                filesystem.unlink(
                    self.request_header(),
                    self.request.nodeid(),
                    x.name().as_ref(),
                    self.reply(),
                );
            }
            ll::Operation::RmDir(x) => {
                filesystem.rmdir(
                    self.request_header(),
                    self.request.nodeid(),
                    x.name().as_ref(),
                    self.reply(),
                );
            }
            ll::Operation::SymLink(x) => {
                filesystem.symlink(
                    self.request_header(),
                    self.request.nodeid(),
                    x.link_name().as_ref(),
                    Path::new(x.target()),
                    self.owner(),
                    &self.security_contexts(),
                    self.reply(),
                );
            }
            ll::Operation::Rename(x) => {
                // Only macFUSE carries flags on the plain rename opcode. Everywhere else the
                // extended flags arrive via FUSE_RENAME2.
                #[cfg(target_os = "macos")]
                let flags = x.flags();
                #[cfg(not(target_os = "macos"))]
                let flags = crate::RenameFlags::empty();
                filesystem.rename(
                    self.request_header(),
                    self.request.nodeid(),
                    x.src().name.as_ref(),
                    x.dest().dir,
                    x.dest().name.as_ref(),
                    flags,
                    self.whiteout_owner(flags),
                    self.reply(),
                );
            }
            ll::Operation::Link(x) => {
                filesystem.link(
                    self.request_header(),
                    x.inode_no(),
                    self.request.nodeid(),
                    x.dest().name.as_ref(),
                    self.reply(),
                );
            }
            ll::Operation::Open(x) => {
                filesystem.open(
                    self.request_header(),
                    self.request.nodeid(),
                    x.flags(),
                    x.kill_suid_gid(),
                    self.reply(),
                );
            }
            ll::Operation::Read(x) => {
                filesystem.read(
                    self.request_header(),
                    self.request.nodeid(),
                    x.file_handle(),
                    x.offset()?,
                    x.size(),
                    x.flags(),
                    x.lock_owner(),
                    self.reply(),
                );
            }
            ll::Operation::Write(x) => {
                filesystem.write(
                    self.request_header(),
                    self.request.nodeid(),
                    x.file_handle(),
                    x.offset()?,
                    x.data(),
                    x.write_flags(),
                    x.flags(),
                    x.lock_owner(),
                    self.reply(),
                );
            }
            ll::Operation::Flush(x) => {
                filesystem.flush(
                    self.request_header(),
                    self.request.nodeid(),
                    x.file_handle(),
                    x.lock_owner(),
                    self.reply(),
                );
            }
            ll::Operation::Release(x) => {
                filesystem.release(
                    self.request_header(),
                    self.request.nodeid(),
                    x.file_handle(),
                    x.flags(),
                    x.lock_owner(),
                    x.flush(),
                    self.reply(),
                );
            }
            ll::Operation::FSync(x) => {
                filesystem.fsync(
                    self.request_header(),
                    self.request.nodeid(),
                    x.file_handle(),
                    x.fdatasync(),
                    self.reply(),
                );
            }
            ll::Operation::OpenDir(x) => {
                filesystem.opendir(
                    self.request_header(),
                    self.request.nodeid(),
                    x.flags(),
                    self.reply(),
                );
            }
            ll::Operation::ReadDir(x) => {
                filesystem.readdir(
                    self.request_header(),
                    self.request.nodeid(),
                    x.file_handle(),
                    x.offset(),
                    ReplyDirectory::new(self.request.unique(), self.sender(), x.size() as usize),
                );
            }
            ll::Operation::ReleaseDir(x) => {
                filesystem.releasedir(
                    self.request_header(),
                    self.request.nodeid(),
                    x.file_handle(),
                    x.flags(),
                    self.reply(),
                );
            }
            ll::Operation::FSyncDir(x) => {
                filesystem.fsyncdir(
                    self.request_header(),
                    self.request.nodeid(),
                    x.file_handle(),
                    x.fdatasync(),
                    self.reply(),
                );
            }
            ll::Operation::StatFs(_) => {
                filesystem.statfs(self.request_header(), self.request.nodeid(), self.reply());
            }
            ll::Operation::SetXAttr(x) => {
                // A flag the filesystem cannot be told of may ask it to drop privileges, and
                // acknowledging that without doing so would leave them in place
                if x.setxattr_flags() & !FUSE_SETXATTR_ACL_KILL_SGID != 0 {
                    return Err(Errno::ENOTSUP);
                }
                filesystem.setxattr(
                    self.request_header(),
                    self.request.nodeid(),
                    x.name(),
                    x.value(),
                    XattrFlags::from_bits_retain(x.flags()),
                    x.position(),
                    x.setxattr_flags() & FUSE_SETXATTR_ACL_KILL_SGID != 0,
                    self.reply(),
                );
            }
            ll::Operation::GetXAttr(x) => {
                filesystem.getxattr(
                    self.request_header(),
                    self.request.nodeid(),
                    x.name(),
                    x.size(),
                    self.reply(),
                );
            }
            ll::Operation::ListXAttr(x) => {
                filesystem.listxattr(
                    self.request_header(),
                    self.request.nodeid(),
                    x.size(),
                    self.reply(),
                );
            }
            ll::Operation::RemoveXAttr(x) => {
                filesystem.removexattr(
                    self.request_header(),
                    self.request.nodeid(),
                    x.name(),
                    self.reply(),
                );
            }
            ll::Operation::Access(x) => {
                filesystem.access(
                    self.request_header(),
                    self.request.nodeid(),
                    x.mask(),
                    self.reply(),
                );
            }
            ll::Operation::Create(x) => {
                filesystem.create(
                    self.request_header(),
                    self.request.nodeid(),
                    x.name().as_ref(),
                    Mode::permissions_of(x.mode()),
                    Mode::permissions_of(x.umask()),
                    OpenFlags(x.flags()),
                    x.kill_suid_gid(),
                    self.owner(),
                    &self.security_contexts(),
                    self.reply(),
                );
            }
            ll::Operation::GetLk(x) => {
                // The pid of the request is always 0: it is not made on behalf of a process
                // that holds a lock
                let lock_type = LockType::from_raw(x.lock().typ).ok_or(Errno::EINVAL)?;
                filesystem.getlk(
                    self.request_header(),
                    self.request.nodeid(),
                    x.file_handle(),
                    x.lock_owner(),
                    x.lock().range.0,
                    x.lock().range.1,
                    lock_type,
                    self.reply(),
                );
            }
            ll::Operation::SetLk(x) if x.flock() => {
                let lock_type = LockType::from_raw(x.lock().typ).ok_or(Errno::EINVAL)?;
                filesystem.flock(
                    self.request_header(),
                    self.request.nodeid(),
                    x.file_handle(),
                    x.lock_owner(),
                    lock_type,
                    x.lock().pid,
                    x.sleep(),
                    self.reply(),
                );
            }
            ll::Operation::SetLk(x) => {
                let lock_type = LockType::from_raw(x.lock().typ).ok_or(Errno::EINVAL)?;
                filesystem.setlk(
                    self.request_header(),
                    self.request.nodeid(),
                    x.file_handle(),
                    x.lock_owner(),
                    x.lock().range.0,
                    x.lock().range.1,
                    lock_type,
                    x.lock().pid,
                    x.sleep(),
                    self.reply(),
                );
            }
            ll::Operation::BMap(x) => {
                filesystem.bmap(
                    self.request_header(),
                    self.request.nodeid(),
                    x.block_size(),
                    x.block(),
                    self.reply(),
                );
            }

            ll::Operation::IoCtl(x) => {
                if x.unrestricted() {
                    return Err(Errno::ENOSYS);
                }
                filesystem.ioctl(
                    self.request_header(),
                    self.request.nodeid(),
                    x.file_handle(),
                    x.flags(),
                    x.command(),
                    x.in_data(),
                    x.out_size(),
                    self.reply(),
                );
            }
            ll::Operation::Poll(x) => {
                // The kernel wants to be notified only if something waits for the file
                let waited_for = x.flags().contains(PollFlags::FUSE_POLL_SCHEDULE_NOTIFY);
                let notifier = waited_for.then(|| {
                    PollNotifier::new(
                        se.ch.sender(),
                        x.kernel_handle(),
                        se.kernel_capabilities,
                        se.kernel_abi,
                    )
                });
                filesystem.poll(
                    self.request_header(),
                    self.request.nodeid(),
                    x.file_handle(),
                    x.events(),
                    notifier,
                    self.reply(),
                );
            }
            ll::Operation::NotifyReply(_) => {
                // Answers FUSE_NOTIFY_RETRIEVE, which fuser never sends
                return Err(Errno::ENOSYS);
            }
            ll::Operation::BatchForget(x) => {
                filesystem.batch_forget(self.request_header(), Forget::slice_from_inner(x.nodes())); // no reply
            }
            ll::Operation::FAllocate(x) => {
                filesystem.fallocate(
                    self.request_header(),
                    self.request.nodeid(),
                    x.file_handle(),
                    x.offset()?,
                    x.len()?,
                    FallocateFlags::from_bits_retain(x.mode()),
                    self.reply(),
                );
            }
            ll::Operation::ReadDirPlus(x) => {
                filesystem.readdirplus(
                    self.request_header(),
                    self.request.nodeid(),
                    x.file_handle(),
                    x.offset(),
                    ReplyDirectoryPlus::new(
                        self.request.unique(),
                        self.sender(),
                        x.size() as usize,
                    ),
                );
            }
            ll::Operation::Rename2(x) => {
                filesystem.rename(
                    self.request_header(),
                    x.from().dir,
                    x.from().name.as_ref(),
                    x.to().dir,
                    x.to().name.as_ref(),
                    x.flags(),
                    self.whiteout_owner(x.flags()),
                    self.reply(),
                );
            }
            ll::Operation::Lseek(x) => {
                // As the kernel answers a whence that it does not know
                let whence = Whence::from_raw(x.whence()).ok_or(Errno::EINVAL)?;
                // There is neither data nor a hole before the start of a file
                let offset = u64::try_from(x.offset()).map_err(|_| Errno::ENXIO)?;
                filesystem.lseek(
                    self.request_header(),
                    self.request.nodeid(),
                    x.file_handle(),
                    offset,
                    whence,
                    self.reply(),
                );
            }
            ll::Operation::CopyFileRange(x) => {
                let (i, o) = (x.src()?, x.dest()?);
                let len = if x.is_64_bit() {
                    x.len()
                } else {
                    x.len().min(max_32_bit_copy_len())
                };
                let reply =
                    ReplyCopyFileRange::new(self.request.unique(), self.sender(), x.is_64_bit());
                filesystem.copy_file_range(
                    self.request_header(),
                    i.inode,
                    i.file_handle,
                    i.offset,
                    o.inode,
                    o.file_handle,
                    o.offset,
                    len,
                    x.flags(),
                    reply,
                );
            }
            ll::Operation::SyncFs(_x) => {
                filesystem.syncfs(self.request_header(), self.request.nodeid(), self.reply());
            }
            ll::Operation::StatX(x) => {
                filesystem.statx(
                    self.request_header(),
                    self.request.nodeid(),
                    x.file_handle(),
                    x.mask(),
                    self.reply(),
                );
            }
            ll::Operation::TmpFile(x) => {
                filesystem.tmpfile(
                    self.request_header(),
                    self.request.nodeid(),
                    Mode::permissions_of(x.mode()),
                    Mode::permissions_of(x.umask()),
                    OpenFlags(x.flags()),
                    x.kill_suid_gid(),
                    self.owner(),
                    &self.security_contexts(),
                    self.reply(),
                );
            }
            #[cfg(target_os = "macos")]
            ll::Operation::SetVolName(x) => {
                filesystem.setvolname(self.request_header(), x.name(), self.reply());
            }
        }
        Ok(None)
    }

    /// The owner for an inode this request creates.
    ///
    /// On an idmapped mount these are the caller's ids mapped through the mount's idmapping,
    /// which is why they are not the caller's ids; otherwise they are the caller's unchanged.
    fn owner(&self) -> Owner {
        Owner {
            uid: self.request.header().uid,
            gid: self.request.header().gid,
            // The kernel sends just the one, and only to the requests that create an inode
            supplementary_gid: self.request.extensions().supplementary_groups().next(),
        }
    }

    /// The labels the kernel sent for the inode this request creates
    fn security_contexts(&self) -> Vec<SecurityContext<'a>> {
        self.request
            .extensions()
            .security_contexts()
            .map(|(name, value)| SecurityContext {
                name: OsStr::from_bytes(name),
                value,
            })
            .collect()
    }

    /// The owner for the inode a `RENAME_WHITEOUT` leaves behind, and `None` for any other
    /// rename, which creates no inode for anyone to own.
    ///
    /// The flags decide this rather than whether ids were sent: off an idmapped mount every
    /// request carries them, so reading them alone would name an owner for renames that
    /// create nothing.
    #[cfg_attr(not(target_os = "linux"), expect(unused_variables))]
    fn whiteout_owner(&self, flags: crate::RenameFlags) -> Option<Owner> {
        // Whiteouts are Linux's; no other platform has a rename that creates an inode
        #[cfg(not(target_os = "linux"))]
        return None;

        #[cfg(target_os = "linux")]
        {
            if !flags.contains(crate::RenameFlags::RENAME_WHITEOUT) {
                return None;
            }
            let owner = self.owner();
            (owner.uid != crate::FUSE_INVALID_UIDGID && owner.gid != crate::FUSE_INVALID_UIDGID)
                .then_some(owner)
        }
    }

    /// Create a reply object for this request that can be passed to the filesystem
    /// implementation and makes sure that a request is replied exactly once
    pub(crate) fn reply<T: Reply>(&self) -> T {
        Reply::new(self.request.unique(), self.sender())
    }

    /// Where a reply to this request is sent. The first one taken takes the request out of
    /// those its event loop tracks, once it is sent: every reply is to be made with one
    fn sender(&self) -> ReplySender {
        match self.tracked.take() {
            Some(requests) => ReplySender::Tracked(requests, self.ch.clone()),
            None => ReplySender::Channel(self.ch.clone()),
        }
    }

    /// Returns a Request reference for this request
    #[inline]
    fn request_header(&self) -> &Request {
        Request::ref_cast(self.masked_header.as_ref().unwrap_or(self.request.header()))
    }
}
