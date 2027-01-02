//! FUSE over io_uring (layr patch, Linux 6.14 and later with `fuse.enable_uring=1`).
//!
//! One thread per possible CPU, pinned to it, with its own io_uring and ring entries. The kernel
//! queues a request on the ring of the CPU where the caller runs, so the thread that serves it
//! and the caller share a CPU: no wakeup crosses CPUs (costly in a virtual machine). FORGET and
//! INTERRUPT still come through `/dev/fuse`, so the normal session threads keep running.
//!
//! A request arrives split in three parts (the `fuse_in_header`, the operation header, the
//! payload). This module joins them into a reusable `/dev/fuse`-layout staging buffer, dispatches
//! with a sender that writes the reply directly into the kernel-registered ring entry buffer (zero
//! per-request reply allocation or second copy), and commits the entry back to the kernel.

use std::fmt;
use std::io;
use std::os::fd::AsRawFd;
use std::os::fd::FromRawFd;
use std::os::fd::OwnedFd;
use std::sync::Arc;
use std::sync::Condvar;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU32;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::thread::JoinHandle;

use crate::Filesystem;
use crate::channel::Channel;
use crate::channel::ChannelSender;
use crate::dev_fuse::DevFuse;
use crate::interrupt::InFlight;
use crate::ll::Version;
use crate::ll::flags::init_flags::InitFlags;
use crate::request::RequestWithSender;
use crate::session::FilesystemHolder;
use crate::session::SessionACL;
use crate::session::SessionEventLoop;
use crate::session::set_current_session;

const IORING_OP_URING_CMD: u8 = 46;
const IORING_SETUP_SQE128: u32 = 1 << 10;
const IORING_SETUP_SINGLE_ISSUER: u32 = 1 << 12;
const IORING_SETUP_DEFER_TASKRUN: u32 = 1 << 13;
const IORING_ENTER_GETEVENTS: u32 = 1;
const IORING_OFF_SQ_RING: i64 = 0;
const IORING_OFF_CQ_RING: i64 = 0x800_0000;
const IORING_OFF_SQES: i64 = 0x1000_0000;
const CMD_REGISTER: u32 = 1;
const CMD_COMMIT_AND_FETCH: u32 = 2;
/// `struct fuse_uring_req_header`: in_out (128), op_in (128), ring_ent_in_out (32).
const HEADER: usize = 288;
const OP_IN: usize = 128;
const ENT_IN_OUT: usize = 256;
const IN_HEADER: usize = 40;
const OUT_HEADER: usize = 16;
/// Ring entries per queue: 2 gives minimum double-buffering for a single synchronous worker
/// thread per queue (one entry in dispatch while the other stays armed in the kernel). Larger
/// depths only increase pinned memory (`ENTRIES * 1 MiB * num_possible_cpus`) with no added
/// per-queue parallelism.
const ENTRIES: usize = 2;

#[repr(C)]
#[derive(Default)]
struct SqOff {
    head: u32,
    tail: u32,
    ring_mask: u32,
    ring_entries: u32,
    flags: u32,
    dropped: u32,
    array: u32,
    resv1: u32,
    user_addr: u64,
}

#[repr(C)]
#[derive(Default)]
struct CqOff {
    head: u32,
    tail: u32,
    ring_mask: u32,
    ring_entries: u32,
    overflow: u32,
    cqes: u32,
    flags: u32,
    resv1: u32,
    user_addr: u64,
}

#[repr(C)]
#[derive(Default)]
struct Params {
    sq_entries: u32,
    cq_entries: u32,
    flags: u32,
    sq_thread_cpu: u32,
    sq_thread_idle: u32,
    features: u32,
    wq_fd: u32,
    resv: [u32; 3],
    sq_off: SqOff,
    cq_off: CqOff,
}

/// Owned `mmap(2)` region that unmaps automatically on partial-init error or drop.
struct RingMap {
    ptr: *mut u8,
    len: usize,
}

impl RingMap {
    fn new(fd: i32, len: usize, off: i64) -> io::Result<Self> {
        // SAFETY: shared mapping of the ring descriptor at a documented offset.
        let p = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED | libc::MAP_POPULATE,
                fd,
                off,
            )
        };
        if p == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { ptr: p.cast(), len })
    }
}

impl Drop for RingMap {
    fn drop(&mut self) {
        // SAFETY: `self.ptr..self.ptr+self.len` belongs exclusively to this mapping.
        unsafe {
            libc::munmap(self.ptr.cast(), self.len);
        }
    }
}

/// A minimal io_uring with 128-byte submission entries.
/// Fields drop in declaration order: mappings unmap before `fd` closes.
struct Ring {
    sqes: RingMap,
    cq: Option<RingMap>,
    sq: RingMap,
    fd: OwnedFd,
    p: Params,
    pending: u32,
}

impl Ring {
    fn new(entries: u32) -> io::Result<Ring> {
        let mut p = Params {
            flags: IORING_SETUP_SQE128 | IORING_SETUP_SINGLE_ISSUER | IORING_SETUP_DEFER_TASKRUN,
            ..Default::default()
        };
        // SAFETY: io_uring_setup with a valid params struct.
        let raw_fd =
            unsafe { libc::syscall(libc::SYS_io_uring_setup, entries, &mut p as *mut Params) }
                as i32;
        if raw_fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: newly created io_uring descriptor owned by this Ring.
        let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
        let sq_len = p.sq_off.array as usize + p.sq_entries as usize * 4;
        let cq_len = p.cq_off.cqes as usize + p.cq_entries as usize * 16;
        let single = p.features & 1 != 0;
        let sq = RingMap::new(
            fd.as_raw_fd(),
            if single { sq_len.max(cq_len) } else { sq_len },
            IORING_OFF_SQ_RING,
        )?;
        let cq = if single {
            None
        } else {
            Some(RingMap::new(fd.as_raw_fd(), cq_len, IORING_OFF_CQ_RING)?)
        };
        let sqes = RingMap::new(fd.as_raw_fd(), p.sq_entries as usize * 128, IORING_OFF_SQES)?;
        Ok(Ring {
            sqes,
            cq,
            sq,
            fd,
            p,
            pending: 0,
        })
    }

    fn cq_ptr(&self) -> *mut u8 {
        self.cq.as_ref().map_or(self.sq.ptr, |m| m.ptr)
    }

    fn u32_at(base: *mut u8, off: u32) -> &'static AtomicU32 {
        // SAFETY: the offset is one of the kernel's ring offsets inside the mapping.
        unsafe { &*(base.add(off as usize) as *const AtomicU32) }
    }

    /// Queue a URING_CMD entry for the FUSE device.
    fn push_cmd(
        &mut self,
        dev: i32,
        cmd_op: u32,
        iov: u64,
        user_data: u64,
        commit_id: u64,
        qid: u16,
    ) {
        let tail_a = Ring::u32_at(self.sq.ptr, self.p.sq_off.tail);
        let mask = Ring::u32_at(self.sq.ptr, self.p.sq_off.ring_mask).load(Ordering::Relaxed);
        let tail = tail_a.load(Ordering::Relaxed);
        let idx = tail & mask;
        // SAFETY: entry `idx` of the submission array, 128 bytes, owned by us until submitted.
        unsafe {
            let sqe = self.sqes.ptr.add(idx as usize * 128);
            std::ptr::write_bytes(sqe, 0, 128);
            *sqe = IORING_OP_URING_CMD;
            (sqe.add(4) as *mut i32).write_unaligned(dev);
            (sqe.add(8) as *mut u32).write_unaligned(cmd_op);
            (sqe.add(16) as *mut u64).write_unaligned(iov);
            (sqe.add(24) as *mut u32).write_unaligned(if iov != 0 { 2 } else { 0 });
            (sqe.add(32) as *mut u64).write_unaligned(user_data);
            // struct fuse_uring_cmd_req in the command area.
            (sqe.add(48 + 8) as *mut u64).write_unaligned(commit_id);
            (sqe.add(48 + 16) as *mut u16).write_unaligned(qid);
            let array = self.sq.ptr.add(self.p.sq_off.array as usize) as *mut u32;
            array.add(idx as usize).write(idx);
        }
        tail_a.store(tail.wrapping_add(1), Ordering::Release);
        self.pending += 1;
    }

    /// Submit queued entries without blocking for completions, passing `IORING_ENTER_GETEVENTS`
    /// with `min_complete = 0` so `DEFER_TASKRUN` flushes immediate `CMD_REGISTER` error CQEs.
    fn submit_only(&mut self) -> io::Result<()> {
        while self.pending > 0 {
            // SAFETY: io_uring_enter on our ring.
            let r = unsafe {
                libc::syscall(
                    libc::SYS_io_uring_enter,
                    self.fd.as_raw_fd(),
                    self.pending,
                    0u32,
                    IORING_ENTER_GETEVENTS,
                    std::ptr::null::<u8>(),
                    0usize,
                )
            };
            if r > 0 {
                self.pending -= (r as u32).min(self.pending);
            } else if r == 0 {
                return Err(io::Error::other("io_uring_enter submitted 0 entries"));
            } else {
                let e = io::Error::last_os_error();
                if e.raw_os_error() != Some(libc::EINTR) {
                    return Err(e);
                }
            }
        }
        Ok(())
    }

    /// Submit the queued entries and wait for at least one completion.
    fn submit_and_wait(&mut self) -> io::Result<()> {
        loop {
            // SAFETY: io_uring_enter on our ring.
            let r = unsafe {
                libc::syscall(
                    libc::SYS_io_uring_enter,
                    self.fd.as_raw_fd(),
                    self.pending,
                    1u32,
                    IORING_ENTER_GETEVENTS,
                    std::ptr::null::<u8>(),
                    0usize,
                )
            };
            if r >= 0 {
                self.pending -= (r as u32).min(self.pending);
                return Ok(());
            }
            let e = io::Error::last_os_error();
            if e.raw_os_error() != Some(libc::EINTR) {
                return Err(e);
            }
        }
    }

    /// The completions so far: (user data, result).
    fn reap(&mut self, out: &mut Vec<(u64, i32)>) {
        let cq = self.cq_ptr();
        let head_a = Ring::u32_at(cq, self.p.cq_off.head);
        let tail = Ring::u32_at(cq, self.p.cq_off.tail).load(Ordering::Acquire);
        let mask = Ring::u32_at(cq, self.p.cq_off.ring_mask).load(Ordering::Relaxed);
        let mut head = head_a.load(Ordering::Relaxed);
        while head != tail {
            // SAFETY: a completion entry (16 bytes) inside the mapping.
            unsafe {
                let cqe = cq.add(self.p.cq_off.cqes as usize + (head & mask) as usize * 16);
                out.push((
                    (cqe as *const u64).read_unaligned(),
                    (cqe.add(8) as *const i32).read_unaligned(),
                ));
            }
            head = head.wrapping_add(1);
        }
        head_a.store(head, Ordering::Release);
    }
}

/// Fixed-address header and payload buffers registered with kernel FUSE io_uring (`CMD_REGISTER`).
/// Owned via raw pointers from `Box::into_raw` (reconstructed only in `Drop` after ring teardown)
/// so moving into `Arc<Mutex<_>>` and deriving transient slices never retags/invalidates the
/// kernel-registered `iovec` pointers under Rust's aliasing rules.
pub(crate) struct UringEntryBuf {
    header_ptr: *mut u64,
    payload_ptr: *mut u8,
    payload_len: usize,
    generation: u64,
    writable: bool,
    replied: bool,
    overflow: bool,
    reply_payload_len: usize,
}

// SAFETY: `UringEntryBuf` exclusively owns its heap allocations; kernel DMA only runs while the
// entry is committed to io_uring (never concurrently with locked Rust access).
unsafe impl Send for UringEntryBuf {}

impl Drop for UringEntryBuf {
    fn drop(&mut self) {
        // SAFETY: pointers were allocated by `Box::into_raw` in `UringEntryBuf::new` and are freed
        // only after `Ring` has dropped and closed the io_uring descriptor.
        unsafe {
            drop(Box::from_raw(self.header_ptr as *mut [u64; HEADER / 8]));
            drop(Box::from_raw(std::ptr::slice_from_raw_parts_mut(
                self.payload_ptr,
                self.payload_len,
            )));
        }
    }
}

impl fmt::Debug for UringEntryBuf {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UringEntryBuf")
            .field("payload_cap", &self.payload_len)
            .field("generation", &self.generation)
            .field("replied", &self.replied)
            .field("reply_payload_len", &self.reply_payload_len)
            .finish()
    }
}

impl UringEntryBuf {
    pub(crate) fn new(payload_len: usize) -> Self {
        let header_ptr = Box::into_raw(Box::new([0u64; HEADER / 8])) as *mut u64;
        let payload_ptr = Box::into_raw(vec![0u8; payload_len].into_boxed_slice()) as *mut u8;
        Self {
            header_ptr,
            payload_ptr,
            payload_len,
            generation: 0,
            writable: false,
            replied: false,
            overflow: false,
            reply_payload_len: 0,
        }
    }

    fn iov(&self) -> Box<[libc::iovec; 2]> {
        Box::new([
            libc::iovec {
                iov_base: self.header_ptr.cast(),
                iov_len: HEADER,
            },
            libc::iovec {
                iov_base: self.payload_ptr.cast(),
                iov_len: self.payload_len,
            },
        ])
    }

    fn header_bytes(&self) -> &[u8] {
        // SAFETY: `header_ptr` points to `HEADER` initialized bytes not accessed by kernel now.
        unsafe { std::slice::from_raw_parts(self.header_ptr.cast(), HEADER) }
    }

    fn header_bytes_mut(&mut self) -> &mut [u8] {
        // SAFETY: `header_ptr` points to `HEADER` initialized bytes exclusively owned under lock.
        unsafe { std::slice::from_raw_parts_mut(self.header_ptr.cast(), HEADER) }
    }

    fn payload_bytes(&self) -> &[u8] {
        // SAFETY: `payload_ptr` points to `payload_len` initialized bytes not accessed by kernel now.
        unsafe { std::slice::from_raw_parts(self.payload_ptr, self.payload_len) }
    }

    fn begin_dispatch(&mut self) -> u64 {
        self.generation = self.generation.wrapping_add(1);
        self.writable = true;
        self.replied = false;
        self.overflow = false;
        self.reply_payload_len = 0;
        self.generation
    }

    pub(crate) fn write_reply(
        &mut self,
        expected_gen: u64,
        bufs: &[io::IoSlice<'_>],
    ) -> io::Result<()> {
        if !self.writable || self.replied || self.generation != expected_gen {
            return Err(io::Error::from_raw_os_error(libc::EIO));
        }
        let total: usize = bufs.iter().map(|b| b.len()).sum();
        if total < OUT_HEADER {
            return Ok(());
        }
        let data_len = total - OUT_HEADER;
        if data_len > self.payload_len {
            self.replied = true;
            self.overflow = true;
            self.reply_payload_len = data_len;
            return Ok(());
        }
        let mut pos = 0usize;
        // SAFETY: disjoint allocations (`header_ptr` and `payload_ptr`), exclusively locked here.
        let hdr: &mut [u8] =
            unsafe { std::slice::from_raw_parts_mut(self.header_ptr.cast(), HEADER) };
        let payload: &mut [u8] =
            unsafe { std::slice::from_raw_parts_mut(self.payload_ptr, self.payload_len) };
        for slice in bufs {
            let b: &[u8] = slice;
            if pos < OUT_HEADER {
                let take = (OUT_HEADER - pos).min(b.len());
                hdr[pos..pos + take].copy_from_slice(&b[..take]);
                pos += take;
                if take < b.len() {
                    let rest = &b[take..];
                    let off = pos - OUT_HEADER;
                    payload[off..off + rest.len()].copy_from_slice(rest);
                    pos += rest.len();
                }
            } else {
                let off = pos - OUT_HEADER;
                payload[off..off + b.len()].copy_from_slice(b);
                pos += b.len();
            }
        }
        self.replied = true;
        self.overflow = false;
        self.reply_payload_len = data_len;
        Ok(())
    }

    fn write_error_header(&mut self, errno: i32, unique: u64) {
        let h = self.header_bytes_mut();
        h[..4].copy_from_slice(&(OUT_HEADER as u32).to_ne_bytes());
        h[4..8].copy_from_slice(&(-errno).to_ne_bytes());
        h[8..16].copy_from_slice(&unique.to_ne_bytes());
        h[ENT_IN_OUT + 16..ENT_IN_OUT + 20].copy_from_slice(&0u32.to_ne_bytes());
    }

    fn finish_dispatch(&mut self, unique: u64) {
        self.writable = false;
        if self.replied && !self.overflow {
            let len = self.reply_payload_len as u32;
            self.header_bytes_mut()[ENT_IN_OUT + 16..ENT_IN_OUT + 20]
                .copy_from_slice(&len.to_ne_bytes());
        } else if self.overflow {
            log::error!(
                "fuse io_uring reply payload ({} bytes) exceeds ring buffer ({} bytes); returning EMSGSIZE",
                self.reply_payload_len,
                self.payload_len
            );
            self.write_error_header(libc::EMSGSIZE, unique);
        } else {
            self.write_error_header(libc::EIO, unique);
        }
    }
}

struct Ent {
    buf: Arc<Mutex<UringEntryBuf>>,
    iov: Box<[libc::iovec; 2]>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum GateState {
    Wait,
    Go,
    Abort,
}

/// Two-phase startup barrier so partial queue failures drop all `io_uring` FDs and join cleanly
/// before `Session::spawn` invokes `fusermount3`.
struct Gate {
    state: Mutex<GateState>,
    cv: Condvar,
}

impl Gate {
    fn new() -> Self {
        Self {
            state: Mutex::new(GateState::Wait),
            cv: Condvar::new(),
        }
    }

    fn wait(&self) -> bool {
        let mut g = self.state.lock().unwrap();
        while *g == GateState::Wait {
            g = self.cv.wait(g).unwrap();
        }
        *g == GateState::Go
    }

    fn release(&self, go: bool) {
        let mut g = self.state.lock().unwrap();
        *g = if go { GateState::Go } else { GateState::Abort };
        self.cv.notify_all();
    }
}

fn pin(cpu: usize) {
    if cpu >= libc::CPU_SETSIZE as usize {
        return;
    }
    // SAFETY: `cpu < CPU_SETSIZE` and `set` is a zeroed stack `cpu_set_t`.
    unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        libc::CPU_SET(cpu, &mut set);
        libc::sched_setaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &set);
    }
}

/// Parse Linux sysfs cpulist syntax (e.g. `0-31`, `0-3,8-11`, `0`) into `num_possible_cpus()`.
/// Kernel `fs/fuse/dev_uring.c` allocates `num_possible_cpus()` queues and waits for every queue
/// to register before the mount becomes ready, so parse failure returns `None` rather than
/// guessing `1`.
pub(crate) fn parse_cpu_count(raw: &str) -> Option<usize> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    let mut cpus = Vec::new();
    for part in s.split(',') {
        let part = part.trim();
        if part.is_empty() {
            return None;
        }
        if let Some((a, b)) = part.split_once('-') {
            let start: usize = a.parse().ok()?;
            let end: usize = b.parse().ok()?;
            if start > end || end.saturating_sub(start) >= 65_536 {
                return None;
            }
            cpus.extend(start..=end);
        } else {
            cpus.push(part.parse::<usize>().ok()?);
        }
    }
    cpus.sort_unstable();
    cpus.dedup();
    (!cpus.is_empty()).then_some(cpus.len())
}

pub(crate) fn possible_cpu_count() -> Option<usize> {
    let raw = std::fs::read_to_string("/sys/devices/system/cpu/possible").ok()?;
    parse_cpu_count(&raw)
}

/// Invokes an optional fatal-error callback once if a runtime queue exits unexpectedly or panics.
struct FatalGuard {
    on_fatal: Option<Arc<dyn Fn() + Send + Sync>>,
    fired: Arc<AtomicBool>,
    armed: bool,
}

impl Drop for FatalGuard {
    fn drop(&mut self) {
        if self.armed && !self.fired.swap(true, Ordering::AcqRel) {
            if let Some(cb) = self.on_fatal.take() {
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| cb()));
            }
        }
    }
}

/// Start and register all `io_uring` queue threads using a two-phase barrier:
/// - Phase 1: every thread allocates its buffers and calls `Ring::new(8)` before any `CMD_REGISTER`.
/// - Phase 2: every thread submits `CMD_REGISTER` and checks immediate error CQEs before entering
///   `submit_and_wait`.
///
/// On any failure, all already-spawned threads abort, drop their rings (freeing every `io_uring`
/// fd), and are joined before `Err` returns so unmount never hits `EMFILE` or wedges.
#[allow(clippy::too_many_arguments)]
pub(crate) fn spawn<FS: Filesystem>(
    fs: Arc<FilesystemHolder<FS>>,
    dev: Arc<DevFuse>,
    allowed: SessionACL,
    session_owner: nix::unistd::Uid,
    negotiated: InitFlags,
    kernel_capabilities: InitFlags,
    kernel_abi: Option<Version>,
    in_flight: Arc<InFlight>,
    base_index: usize,
    session_id: u64,
    payload: usize,
    num_queues: usize,
    on_fatal: Option<Arc<dyn Fn() + Send + Sync>>,
) -> io::Result<Vec<JoinHandle<io::Result<()>>>> {
    let (p1_tx, p1_rx) = mpsc::channel::<io::Result<()>>();
    let (p2_tx, p2_rx) = mpsc::channel::<io::Result<()>>();
    let gate1 = Arc::new(Gate::new());
    let gate2 = Arc::new(Gate::new());
    let fatal_fired = Arc::new(AtomicBool::new(false));
    let mut threads = Vec::with_capacity(num_queues);

    let abort_and_join = |threads: Vec<JoinHandle<io::Result<()>>>| {
        gate1.release(false);
        gate2.release(false);
        for t in threads {
            let _ = t.join();
        }
    };

    for q in 0..num_queues {
        let (fs, dev, in_flight) = (fs.clone(), dev.clone(), in_flight.clone());
        let (tx1, tx2) = (p1_tx.clone(), p2_tx.clone());
        let (g1, g2) = (gate1.clone(), gate2.clone());
        let (on_fatal, fatal_fired) = (on_fatal.clone(), fatal_fired.clone());
        match std::thread::Builder::new()
            .name(format!("fuser-uring-{q}"))
            .spawn(move || {
                set_current_session(session_id);
                let mut tx1 = Some(tx1);
                let mut tx2 = Some(tx2);
                let mut fatal = FatalGuard {
                    on_fatal,
                    fired: fatal_fired,
                    armed: false,
                };
                match queue_loop(
                    q,
                    fs,
                    dev,
                    allowed,
                    session_owner,
                    negotiated,
                    kernel_capabilities,
                    kernel_abi,
                    in_flight,
                    base_index + q,
                    payload,
                    &mut tx1,
                    &g1,
                    &mut tx2,
                    &g2,
                    &mut fatal.armed,
                ) {
                    Ok(()) => {
                        fatal.armed = false;
                        Ok(())
                    }
                    Err(e) => {
                        if let Some(tx) = tx1.take() {
                            fatal.armed = false;
                            let _ = tx.send(Err(e));
                            Ok(())
                        } else if let Some(tx) = tx2.take() {
                            fatal.armed = false;
                            let _ = tx.send(Err(e));
                            Ok(())
                        } else if matches!(
                            e.raw_os_error(),
                            Some(
                                libc::ENODEV
                                    | libc::ECANCELED
                                    | libc::ENOTCONN
                                    | libc::ECONNABORTED
                            )
                        ) {
                            // Normal unmount or fusectl abort on Linux 6.14+ (`fs/fuse/dev_uring.c`).
                            fatal.armed = false;
                            Ok(())
                        } else {
                            log::warn!("fuse io_uring queue {q}: {e}");
                            // `FatalGuard::drop` triggers connection-specific teardown once.
                            Err(e)
                        }
                    }
                }
            }) {
            Ok(t) => threads.push(t),
            Err(e) => {
                drop(p1_tx);
                drop(p2_tx);
                abort_and_join(threads);
                return Err(e);
            }
        }
    }
    drop(p1_tx);
    drop(p2_tx);

    let collect_phase = |rx: mpsc::Receiver<io::Result<()>>, label: &str| -> io::Result<()> {
        let mut ok = 0usize;
        let mut first_err: Option<io::Error> = None;
        for res in rx {
            match res {
                Ok(()) => ok += 1,
                Err(e) => {
                    if first_err.is_none() {
                        first_err = Some(e);
                    }
                }
            }
        }
        if let Some(err) = first_err {
            return Err(err);
        }
        if ok != num_queues {
            return Err(io::Error::other(format!(
                "fuse io_uring {label} only succeeded on {ok} of {num_queues} queues"
            )));
        }
        Ok(())
    };

    // Phase 1: all queues allocate buffers and open their io_uring fd before anyone registers.
    if let Err(err) = collect_phase(p1_rx, "ring setup") {
        abort_and_join(threads);
        return Err(err);
    }
    gate1.release(true);

    // Phase 2: all queues submit CMD_REGISTER and verify no immediate error CQE.
    if let Err(err) = collect_phase(p2_rx, "queue registration") {
        abort_and_join(threads);
        return Err(err);
    }
    gate2.release(true);

    Ok(threads)
}

#[allow(clippy::too_many_arguments)]
fn queue_loop<FS: Filesystem>(
    q: usize,
    fs: Arc<FilesystemHolder<FS>>,
    dev: Arc<DevFuse>,
    allowed: SessionACL,
    session_owner: nix::unistd::Uid,
    negotiated: InitFlags,
    kernel_capabilities: InitFlags,
    kernel_abi: Option<Version>,
    in_flight: Arc<InFlight>,
    index: usize,
    payload: usize,
    p1_tx: &mut Option<mpsc::Sender<io::Result<()>>>,
    gate1: &Gate,
    p2_tx: &mut Option<mpsc::Sender<io::Result<()>>>,
    gate2: &Gate,
    runtime_armed: &mut bool,
) -> io::Result<()> {
    pin(q);
    let payload = payload.max(1 << 20);
    // Declare `ents` BEFORE `ring` so Rust drops `ring` (closing the io_uring fd) before freeing
    // the kernel-registered entry buffers on exit.
    let ents: Vec<Ent> = (0..ENTRIES)
        .map(|_| {
            let buf = Arc::new(Mutex::new(UringEntryBuf::new(payload)));
            let iov = buf.lock().unwrap().iov();
            Ent { buf, iov }
        })
        .collect();
    let mut ring = Ring::new(8)?;
    if let Some(tx) = p1_tx.take() {
        let _ = tx.send(Ok(()));
    }
    if !gate1.wait() {
        return Ok(());
    }

    let devfd = dev.as_raw_fd();
    for (i, e) in ents.iter().enumerate() {
        ring.push_cmd(
            devfd,
            CMD_REGISTER,
            e.iov.as_ptr() as u64,
            i as u64,
            0,
            q as u16,
        );
    }
    ring.submit_only()?;
    let mut done = Vec::new();
    ring.reap(&mut done);
    if let Some(&(_, res)) = done.iter().find(|&&(_, res)| res < 0) {
        return Err(io::Error::from_raw_os_error(-res));
    }
    if let Some(tx) = p2_tx.take() {
        let _ = tx.send(Ok(()));
    }
    if !gate2.wait() {
        return Ok(());
    }
    *runtime_armed = true;

    let se = SessionEventLoop {
        thread_name: format!("fuser-uring-{q}"),
        ch: Channel::new(dev.clone()),
        filesystem: fs,
        allowed,
        session_owner,
        negotiated,
        kernel_capabilities,
        kernel_abi,
        in_flight,
        index,
    };
    // 8-byte aligned request staging buffer (satisfies `ArgumentIterator` alignment check).
    let mut buf_words: Vec<u64> = vec![0u64; (payload + IN_HEADER + OP_IN).div_ceil(8)];
    loop {
        if done.is_empty() {
            ring.submit_and_wait()?;
            ring.reap(&mut done);
        }
        for &(idx, res) in &done {
            let i = idx as usize;
            if res < 0 {
                return Err(io::Error::from_raw_os_error(-res));
            }
            let e = &ents[i];
            let (unique, commit_id, total_len, generation) = {
                let mut g = e.buf.lock().unwrap();
                let h = g.header_bytes();
                let len = u32::from_ne_bytes(h[0..4].try_into().unwrap()) as usize;
                let unique = u64::from_ne_bytes(h[8..16].try_into().unwrap());
                let commit_id =
                    u64::from_ne_bytes(h[ENT_IN_OUT + 8..ENT_IN_OUT + 16].try_into().unwrap());
                let psz =
                    u32::from_ne_bytes(h[ENT_IN_OUT + 16..ENT_IN_OUT + 20].try_into().unwrap())
                        as usize;
                let op = len.saturating_sub(IN_HEADER + psz).min(OP_IN);
                let pcopy = psz.min(g.payload_len);
                let total_len = IN_HEADER + op + pcopy;
                // SAFETY: `buf_words` is 8-byte aligned and sized for `IN_HEADER + OP_IN + payload`.
                let buf: &mut [u8] = unsafe {
                    std::slice::from_raw_parts_mut(buf_words.as_mut_ptr().cast(), total_len)
                };
                buf[..IN_HEADER].copy_from_slice(&h[..IN_HEADER]);
                buf[IN_HEADER..IN_HEADER + op].copy_from_slice(&h[OP_IN..OP_IN + op]);
                buf[IN_HEADER + op..total_len].copy_from_slice(&g.payload_bytes()[..pcopy]);
                // The joined request has the length of a /dev/fuse read.
                buf[0..4].copy_from_slice(&(total_len as u32).to_ne_bytes());
                let generation = g.begin_dispatch();
                (unique, commit_id, total_len, generation)
            };
            // SAFETY: `buf_words[..total_len]` was initialized above and does not alias `e.buf`.
            let buf: &[u8] =
                unsafe { std::slice::from_raw_parts(buf_words.as_ptr().cast(), total_len) };
            match RequestWithSender::new(
                ChannelSender::uring_entry(dev.clone(), e.buf.clone(), generation),
                buf,
                negotiated,
            ) {
                Some(req) => {
                    if let Ok(crate::ll::Operation::Destroy(_)) = req.request.operation() {
                        let reply: crate::reply::ReplyEmpty = req.reply();
                        se.filesystem.destroy();
                        reply.ok();
                    } else {
                        req.dispatch(&se);
                    }
                }
                None => {}
            }
            e.buf.lock().unwrap().finish_dispatch(unique);
            ring.push_cmd(devfd, CMD_COMMIT_AND_FETCH, 0, idx, commit_id, q as u16);
        }
        done.clear();
    }
}

/// Dispatch one synthetic FUSE request through a tracked `io_uring` `ChannelSender::uring_entry`
/// worker slot and return the captured wire reply bytes (used by `layr-vfs-fuse` regression tests).
pub(crate) fn dispatch_captured_tracked<FS: Filesystem>(
    fs: FS,
    raw_req: &[u8],
) -> io::Result<Vec<u8>> {
    let dev = Arc::new(DevFuse::new(std::fs::File::open("/dev/null")?));
    let ch = Channel::new(dev.clone());
    // Slot 0 = normal `/dev/fuse` loop, slot 1 = `io_uring` worker loop with raw device sender in `InFlight`.
    let in_flight = Arc::new(InFlight::new([ch.sender(), ch.sender()]));
    let se = SessionEventLoop {
        thread_name: "fuser-uring-test".to_string(),
        ch,
        filesystem: Arc::new(FilesystemHolder::new(fs)),
        allowed: SessionACL::All,
        session_owner: nix::unistd::geteuid(),
        negotiated: InitFlags::FUSE_OVER_IO_URING,
        kernel_capabilities: InitFlags::FUSE_OVER_IO_URING,
        kernel_abi: Some(Version(7, 43)),
        in_flight: in_flight.clone(),
        index: 1,
    };
    let unique = raw_req
        .get(8..16)
        .and_then(|s| s.try_into().ok())
        .map(u64::from_ne_bytes)
        .unwrap_or(0);
    let entry = Arc::new(Mutex::new(UringEntryBuf::new(1 << 20)));
    let generation = entry.lock().unwrap().begin_dispatch();
    let req = RequestWithSender::new(
        ChannelSender::uring_entry(dev, entry.clone(), generation),
        raw_req,
        se.negotiated,
    )
    .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid synthetic FUSE request"))?;
    req.dispatch(&se);
    in_flight.end();
    let mut g = entry.lock().unwrap();
    g.finish_dispatch(unique);
    let payload_len = u32::from_ne_bytes(
        g.header_bytes()[ENT_IN_OUT + 16..ENT_IN_OUT + 20]
            .try_into()
            .unwrap(),
    ) as usize;
    let mut out = Vec::with_capacity(OUT_HEADER + payload_len);
    out.extend_from_slice(&g.header_bytes()[..OUT_HEADER]);
    out.extend_from_slice(&g.payload_bytes()[..payload_len]);
    Ok(out)
}
