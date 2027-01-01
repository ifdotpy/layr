//! Pure-Rust Linux `ublk` (`io_uring` `IORING_OP_URING_CMD`) userspace block device backend
//! and `BlockBackendMode` selection (`auto` | `ublk` | `nbd`).
//!
//! On Linux 6.0+ nodes with `ublk_drv` (`/dev/ublk-control`), `UblkServer` creates a
//! `/dev/ublkb<id>` block device served over `io_uring` shared memory rings (`UblksrvIoDesc`
//! and `UblksrvIoCmd`) without NBD socket copies. When `/dev/ublk-control` is absent or the
//! container lacks `CAP_SYS_ADMIN` / `io_uring` syscalls (`ENOSYS`/`EPERM`/`ENOENT`), callers
//! fall back cleanly to [`crate::nbd::NbdServer`].

use crate::block_store::BlockBackend;
use BlockBackendMode::*;
use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;

/// Block device transport backend for EROFS / CoW-ext4 mounts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BlockBackendMode {
    /// Prefer `ublk` (`io_uring`) when `/dev/ublk-control` is present on Linux, else `nbd`.
    #[default]
    Auto,
    /// Prefer Linux `ublk` (`io_uring`) with graceful fallback to `nbd` on `ENOSYS`/`EPERM`/`ENOENT`.
    Ublk,
    /// Use classic Linux NBD (`/dev/nbdN`).
    Nbd,
}

impl BlockBackendMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Ublk => "ublk",
            Self::Nbd => "nbd",
        }
    }
}

impl fmt::Display for BlockBackendMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for BlockBackendMode {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "ublk" => Ok(Self::Ublk),
            "nbd" => Ok(Self::Nbd),
            other => bail!("invalid block backend '{other}' (expected one of: auto, ublk, nbd)"),
        }
    }
}

/// Returns `true` when Linux `ublk_drv` control device (`/dev/ublk-control`) is present.
pub fn ublk_available() -> bool {
    cfg!(target_os = "linux") && Path::new(UBLK_CTRL_DEV).exists()
}

/// Resolve `BlockBackendMode::Auto` to a concrete backend (`Ublk` if available, else `Nbd`).
pub fn resolve_block_backend(requested: BlockBackendMode) -> BlockBackendMode {
    resolve_block_backend_with(requested, ublk_available())
}

pub(crate) fn resolve_block_backend_with(requested: BlockBackendMode, has_ublk: bool) -> BlockBackendMode {
    match requested {
        Auto if has_ublk => Ublk,
        Auto => Nbd,
        concrete => concrete,
    }
}

/// Returns `true` if `err` indicates `ublk` is unavailable or disallowed in this kernel/container
/// (`ENOSYS`, `EPERM`, `EACCES`, `ENOENT`, `ENODEV`) and the daemon should fall back to NBD.
pub fn is_ublk_fallback_error(err: &anyhow::Error) -> bool {
    use std::io::ErrorKind;
    err.chain().filter_map(|cause| cause.downcast_ref::<io::Error>()).any(|e| {
        #[cfg(unix)]
        let by_errno = matches!(e.raw_os_error(), Some(libc::ENOSYS | libc::EPERM | libc::EACCES | libc::ENOENT | libc::ENODEV));
        #[cfg(not(unix))]
        let by_errno = false;
        by_errno || matches!(e.kind(), ErrorKind::NotFound | ErrorKind::PermissionDenied | ErrorKind::Unsupported)
    })
}

// =============================================================================
// Linux kernel `include/uapi/linux/ublk_cmd.h` UAPI definitions
// =============================================================================

pub const UBLK_CTRL_DEV: &str = "/dev/ublk-control";

const IOC_RDWR: u32 = 3;

/// `_IOWR('u', nr, T)`: the ioctl encoding of a `ublk` command whose payload is `T`.
const fn ublk_iowr<T>(nr: u32) -> u32 {
    (IOC_RDWR << 30) | (((std::mem::size_of::<T>() as u32) & 0x3fff) << 16) | ((b'u' as u32) << 8) | (nr & 0xff)
}

// Raw control command numbers (Linux 6.0+)
pub const UBLK_CMD_ADD_DEV: u32 = 0x04;
pub const UBLK_CMD_DEL_DEV: u32 = 0x05;
pub const UBLK_CMD_START_DEV: u32 = 0x06;
pub const UBLK_CMD_STOP_DEV: u32 = 0x07;
pub const UBLK_CMD_SET_PARAMS: u32 = 0x08;

// Ioctl-encoded control command opcodes (`_IOWR('u', nr, struct ublksrv_ctrl_cmd)`)
pub const UBLK_U_CMD_ADD_DEV: u32 = ublk_iowr::<UblksrvCtrlCmd>(UBLK_CMD_ADD_DEV);
pub const UBLK_U_CMD_DEL_DEV: u32 = ublk_iowr::<UblksrvCtrlCmd>(UBLK_CMD_DEL_DEV);
pub const UBLK_U_CMD_START_DEV: u32 = ublk_iowr::<UblksrvCtrlCmd>(UBLK_CMD_START_DEV);
pub const UBLK_U_CMD_STOP_DEV: u32 = ublk_iowr::<UblksrvCtrlCmd>(UBLK_CMD_STOP_DEV);
pub const UBLK_U_CMD_SET_PARAMS: u32 = ublk_iowr::<UblksrvCtrlCmd>(UBLK_CMD_SET_PARAMS);

// IO command opcodes
pub const UBLK_IO_FETCH_REQ: u32 = 0x20;
pub const UBLK_IO_COMMIT_AND_FETCH_REQ: u32 = 0x21;

pub const UBLK_U_IO_FETCH_REQ: u32 = ublk_iowr::<UblksrvIoCmd>(UBLK_IO_FETCH_REQ);
pub const UBLK_U_IO_COMMIT_AND_FETCH_REQ: u32 = ublk_iowr::<UblksrvIoCmd>(UBLK_IO_COMMIT_AND_FETCH_REQ);

// IO operation codes (low byte of `UblksrvIoDesc::op_flags`)
pub const UBLK_IO_OP_READ: u8 = 0;
pub const UBLK_IO_OP_WRITE: u8 = 1;
pub const UBLK_IO_OP_FLUSH: u8 = 2;
pub const UBLK_IO_OP_DISCARD: u8 = 3;
pub const UBLK_IO_OP_WRITE_ZEROES: u8 = 5;

// Device & parameter flags
pub const UBLK_F_URING_CMD_COMP_IN_TASK: u64 = 1 << 1;
pub const UBLK_F_CMD_IOCTL_ENCODE: u64 = 1 << 6;

pub const UBLK_PARAM_TYPE_BASIC: u32 = 1 << 0;
pub const UBLK_ATTR_READ_ONLY: u32 = 1 << 0;
pub const UBLK_ATTR_VOLATILE_CACHE: u32 = 1 << 2;

pub const UBLK_IO_RES_OK: i32 = 0;
pub const UBLKSRV_CMD_BUF_OFFSET: u64 = 0;

/// Control command payload passed in `io_uring_sqe::cmd` to `/dev/ublk-control` (32 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UblksrvCtrlCmd {
    pub dev_id: u32,
    pub queue_id: u16,
    pub len: u16,
    pub addr: u64,
    pub data: [u64; 1],
    pub dev_path_len: u16,
    pub pad: u16,
    pub reserved: u32,
}

/// Device registration metadata exchanged with `UBLK_U_CMD_ADD_DEV` / `GET_DEV_INFO` (64 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UblksrvCtrlDevInfo {
    pub nr_hw_queues: u16,
    pub queue_depth: u16,
    pub state: u16,
    pub pad0: u16,
    pub max_io_buf_bytes: u32,
    pub dev_id: u32,
    pub ublksrv_pid: i32,
    pub pad1: u32,
    pub flags: u64,
    pub ublksrv_flags: u64,
    pub owner_uid: u32,
    pub owner_gid: u32,
    pub reserved1: u64,
    pub reserved2: u64,
}

/// Per-tag IO descriptor written by the kernel into the `mmap`'d `/dev/ublkc<id>` ring (24 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UblksrvIoDesc {
    pub op_flags: u32,
    pub nr_sectors: u32,
    pub start_sector: u64,
    pub addr: u64,
}

impl UblksrvIoDesc {
    pub fn op(&self) -> u8 {
        (self.op_flags & 0xff) as u8
    }

    pub fn offset_bytes(&self) -> u64 {
        self.start_sector.saturating_mul(512)
    }

    pub fn len_bytes(&self) -> usize {
        (self.nr_sectors as usize).saturating_mul(512)
    }
}

/// IO completion/fetch command submitted in `io_uring_sqe::cmd` to `/dev/ublkc<id>` (16 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UblksrvIoCmd {
    pub q_id: u16,
    pub tag: u16,
    pub result: i32,
    pub addr: u64,
}

/// Basic block geometry parameters for `UblkParams` (32 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UblkParamBasic {
    pub attrs: u32,
    pub logical_bs_shift: u8,
    pub physical_bs_shift: u8,
    pub io_opt_shift: u8,
    pub io_min_shift: u8,
    pub max_sectors: u32,
    pub chunk_sectors: u32,
    pub dev_sectors: u64,
    pub virt_boundary_mask: u64,
}

/// Discard/trim parameters for `UblkParams` (20 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UblkParamDiscard {
    pub discard_alignment: u32,
    pub discard_granularity: u32,
    pub max_discard_sectors: u32,
    pub max_write_zeroes_sectors: u32,
    pub max_discard_segments: u16,
    pub reserved0: u16,
}

/// Char/block device major/minor numbers returned by `GET_PARAMS` (16 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UblkParamDevt {
    pub char_major: u32,
    pub char_minor: u32,
    pub disk_major: u32,
    pub disk_minor: u32,
}

/// Full block device parameter payload negotiated via `UBLK_U_CMD_SET_PARAMS` (80 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UblkParams {
    pub len: u32,
    pub types: u32,
    pub basic: UblkParamBasic,
    pub discard: UblkParamDiscard,
    pub devt: UblkParamDevt,
}

impl UblkParams {
    /// Build kernel `UblkParams` for a read-only or writable [`BlockBackend`].
    pub fn for_backend(total_bytes: u64, read_only: bool, max_io_buf_bytes: u32) -> Self {
        let dev_sectors = total_bytes.div_ceil(512).max(8);
        let max_sectors = (max_io_buf_bytes / 512).max(8);
        Self {
            len: std::mem::size_of::<Self>() as u32,
            types: UBLK_PARAM_TYPE_BASIC,
            basic: UblkParamBasic {
                attrs: if read_only { UBLK_ATTR_READ_ONLY } else { UBLK_ATTR_VOLATILE_CACHE },
                logical_bs_shift: 9,   // 512 B
                physical_bs_shift: 12, // 4 KiB (matches EROFS/ext4)
                io_opt_shift: 16,      // 64 KiB
                io_min_shift: 12,      // 4 KiB
                max_sectors,
                chunk_sectors: 0,
                dev_sectors,
                virt_boundary_mask: 0,
            },
            discard: UblkParamDiscard::default(),
            devt: UblkParamDevt::default(),
        }
    }
}

/// Execute a single `ublk` IO request against `backend` using `buf` as the transfer buffer.
/// Returns the kernel `ublk` result code (`>= 0` bytes transferred, or negative `-errno`).
pub fn handle_ublk_io_request(backend: &dyn BlockBackend, desc: &UblksrvIoDesc, buf: &mut [u8]) -> i32 {
    #[cfg(unix)]
    use libc::{EINVAL, EIO, ENOTSUP, EROFS};
    #[cfg(not(unix))]
    const EIO: i32 = 5;
    #[cfg(not(unix))]
    const EINVAL: i32 = 22;
    #[cfg(not(unix))]
    const EROFS: i32 = 30;
    #[cfg(not(unix))]
    const ENOTSUP: i32 = 95;
    let (offset, len) = (desc.offset_bytes(), desc.len_bytes());
    let errno_or = |res: Result<()>, ok: i32| if res.is_ok() { ok } else { -EIO };
    match desc.op() {
        UBLK_IO_OP_WRITE if backend.read_only() => -EROFS,
        UBLK_IO_OP_READ | UBLK_IO_OP_WRITE if len > buf.len() => -EINVAL,
        UBLK_IO_OP_READ => errno_or(backend.read_at(offset, &mut buf[..len]), len as i32),
        UBLK_IO_OP_WRITE => errno_or(backend.write_at(offset, &buf[..len]), len as i32),
        UBLK_IO_OP_FLUSH => errno_or(backend.flush(), UBLK_IO_RES_OK),
        UBLK_IO_OP_DISCARD => UBLK_IO_RES_OK,
        UBLK_IO_OP_WRITE_ZEROES => -ENOTSUP,
        _ => -ENOTSUP,
    }
}

/// Active Linux `/dev/ublkb<id>` server backed by `io_uring`; stops and deletes cleanly on `Drop`.
pub struct UblkServer {
    pub dev_id: u32,
    pub dev_path: PathBuf,
    #[cfg(target_os = "linux")]
    inner: Option<linux_ublk::LinuxUblkInner>,
}

impl UblkServer {
    pub fn dev_path(&self) -> &Path {
        &self.dev_path
    }
}

#[cfg(target_os = "linux")]
mod linux_ublk {
    use super::*;
    use anyhow::{Context, anyhow};
    use layr_objects::fsutil::unpoison;
    use std::fs::{self, File, OpenOptions};
    use std::io::Error;
    use std::os::unix::io::{AsRawFd, FromRawFd, OwnedFd};
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::ptr;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::*};
    use std::sync::mpsc;
    use std::thread::{self, JoinHandle};
    use std::time::Duration;

    const SYS_IO_URING_SETUP: libc::c_long = 425;
    const SYS_IO_URING_ENTER: libc::c_long = 426;

    const IORING_SETUP_SQE128: u32 = 1 << 10;
    const IORING_SETUP_CQE32: u32 = 1 << 11;
    const IORING_ENTER_GETEVENTS: u32 = 1 << 0;
    const IORING_OP_READ: u8 = 22;
    const IORING_OP_URING_CMD: u8 = 46;
    const EVENTFD_TAG: u64 = u64::MAX;
    const READ_WORKERS: usize = 8;

    const IORING_OFF_SQ_RING: libc::off_t = 0;
    const IORING_OFF_CQ_RING: libc::off_t = 0x0800_0000;
    const IORING_OFF_SQES: libc::off_t = 0x1000_0000;

    const DEFAULT_QUEUE_DEPTH: u16 = 128;
    const DEFAULT_MAX_IO_BUF_BYTES: u32 = 512 * 1024;

    #[repr(C)]
    #[allow(dead_code)]
    #[derive(Clone, Copy, Default)]
    struct IoSqringOffsets {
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
    #[allow(dead_code)]
    #[derive(Clone, Copy, Default)]
    struct IoCqringOffsets {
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
    #[allow(dead_code)]
    #[derive(Clone, Copy, Default)]
    struct IoUringParams {
        sq_entries: u32,
        cq_entries: u32,
        flags: u32,
        sq_thread_cpu: u32,
        sq_thread_idle: u32,
        features: u32,
        wq_fd: u32,
        resv: [u32; 3],
        sq_off: IoSqringOffsets,
        cq_off: IoCqringOffsets,
    }

    #[repr(C)]
    #[allow(dead_code)]
    #[derive(Clone, Copy)]
    struct IoUringSqe64 {
        opcode: u8,
        flags: u8,
        ioprio: u16,
        fd: i32,
        cmd_op: u32,
        pad1: u32,
        addr: u64,
        len: u32,
        op_flags: u32,
        user_data: u64,
        buf_index: u16,
        personality: u16,
        splice_fd_in: i32,
        cmd: [u8; 16],
    }

    #[repr(C)]
    #[allow(dead_code)]
    #[derive(Clone, Copy)]
    struct IoUringSqe128 {
        base: IoUringSqe64,
        extra: [u8; 64],
    }

    #[repr(C)]
    #[allow(dead_code)]
    #[derive(Clone, Copy, Default)]
    struct IoUringCqe16 {
        user_data: u64,
        res: i32,
        flags: u32,
    }

    #[repr(C)]
    #[allow(dead_code)]
    #[derive(Clone, Copy, Default)]
    struct IoUringCqe32 {
        base: IoUringCqe16,
        big_cqe: [u64; 2],
    }

    /// Owned shared mapping of an `io_uring` or `ublkc` region, unmapped on drop.
    struct Mapping {
        ptr: *mut u8,
        len: usize,
    }

    // A Mapping exclusively owns its kernel ring pages; every mutation goes through `&mut RawRing`.
    unsafe impl Send for Mapping {}
    unsafe impl Sync for Mapping {}

    impl Mapping {
        fn new(fd: &impl AsRawFd, len: usize, prot: libc::c_int, off: libc::off_t, what: &'static str) -> Result<Self> {
            let ptr =
                unsafe { libc::mmap(ptr::null_mut(), len, prot, libc::MAP_SHARED | libc::MAP_POPULATE, fd.as_raw_fd(), off) };
            if ptr == libc::MAP_FAILED {
                return Err(Error::last_os_error()).context(what);
            }
            Ok(Self { ptr: ptr.cast(), len })
        }

        /// Pointer to the `T` at byte offset `off`, an offset the kernel reported for this mapping.
        fn at<T>(&self, off: usize) -> *mut T {
            self.ptr.wrapping_add(off).cast()
        }
    }

    impl Drop for Mapping {
        fn drop(&mut self) {
            unsafe {
                libc::munmap(self.ptr.cast(), self.len);
            }
        }
    }

    // Fields drop in declaration order: the mappings go before the ring descriptor closes.
    struct RawRing {
        sqes: Mapping,
        cq: Mapping,
        sq: Mapping,
        fd: OwnedFd,
        sq_off: IoSqringOffsets,
        cq_off: IoCqringOffsets,
        sqe_stride: usize,
        cqe_stride: usize,
    }

    impl RawRing {
        /// `big_entries` selects the 128-byte SQE / 32-byte CQE layout required by control commands.
        fn new(entries: u32, big_entries: bool) -> Result<Self> {
            let mut params = IoUringParams::default();
            let (sqe_stride, cqe_stride) = if big_entries {
                params.flags = IORING_SETUP_SQE128 | IORING_SETUP_CQE32;
                (size_of::<IoUringSqe128>(), size_of::<IoUringCqe32>())
            } else {
                (size_of::<IoUringSqe64>(), size_of::<IoUringCqe16>())
            };
            let fd_raw = unsafe { libc::syscall(SYS_IO_URING_SETUP, entries as libc::c_uint, &mut params as *mut IoUringParams) };
            if fd_raw < 0 {
                return Err(Error::last_os_error()).context("io_uring_setup failed");
            }
            let fd = unsafe { OwnedFd::from_raw_fd(fd_raw as i32) };

            let sq_len = params.sq_off.array as usize + (params.sq_entries as usize) * size_of::<u32>();
            let cq_len = params.cq_off.cqes as usize + (params.cq_entries as usize) * cqe_stride;
            let map_ring = |len, off| Mapping::new(&fd, len, libc::PROT_READ | libc::PROT_WRITE, off, "mmap io_uring");
            let sq = map_ring(sq_len, IORING_OFF_SQ_RING)?;
            let cq = map_ring(cq_len, IORING_OFF_CQ_RING)?;
            let sqes = map_ring((params.sq_entries as usize) * sqe_stride, IORING_OFF_SQES)?;
            Ok(Self { sqes, cq, sq, fd, sq_off: params.sq_off, cq_off: params.cq_off, sqe_stride, cqe_stride })
        }

        fn push_sqe(&mut self, fill: impl FnOnce(*mut u8, &mut IoUringSqe64)) -> Result<()> {
            let tail_ptr = self.sq.at::<AtomicU32>(self.sq_off.tail as usize);
            let head_ptr = self.sq.at::<AtomicU32>(self.sq_off.head as usize);
            let mask = unsafe { *self.sq.at::<u32>(self.sq_off.ring_mask as usize) };
            let entries = unsafe { *self.sq.at::<u32>(self.sq_off.ring_entries as usize) };
            let tail = unsafe { (*tail_ptr).load(Relaxed) };
            let head = unsafe { (*head_ptr).load(Acquire) };
            if tail.wrapping_sub(head) >= entries {
                bail!("io_uring submission queue full");
            }
            let idx = (tail & mask) as usize;
            let sqe_slot = self.sqes.at::<u8>(idx * self.sqe_stride);
            unsafe {
                ptr::write_bytes(sqe_slot, 0, self.sqe_stride);
                fill(sqe_slot, &mut *(sqe_slot as *mut IoUringSqe64));
                *self.sq.at::<u32>(self.sq_off.array as usize).add(idx) = idx as u32;
                (*tail_ptr).store(tail.wrapping_add(1), Release);
            }
            Ok(())
        }

        fn push_uring_cmd(&mut self, fd: i32, cmd_op: u32, user_data: u64, cmd_bytes: &[u8]) -> Result<()> {
            let max_cmd = self.sqe_stride.saturating_sub(48);
            self.push_sqe(|slot, base| {
                base.opcode = IORING_OP_URING_CMD;
                base.fd = fd;
                base.cmd_op = cmd_op;
                base.user_data = user_data;
                unsafe {
                    ptr::copy_nonoverlapping(cmd_bytes.as_ptr(), slot.add(48), cmd_bytes.len().min(max_cmd));
                }
            })
        }

        fn push_read(&mut self, fd: i32, buf: *mut u8, len: u32, user_data: u64) -> Result<()> {
            self.push_sqe(|_, base| {
                base.opcode = IORING_OP_READ;
                base.fd = fd;
                base.addr = buf as u64;
                base.len = len;
                base.user_data = user_data;
            })
        }

        fn enter(&self, to_submit: u32, min_complete: u32, flags: u32) -> Result<u32> {
            loop {
                let rc = unsafe {
                    libc::syscall(
                        SYS_IO_URING_ENTER,
                        self.fd.as_raw_fd(),
                        to_submit,
                        min_complete,
                        flags,
                        ptr::null::<libc::sigset_t>(),
                        0usize,
                    )
                };
                if rc >= 0 {
                    return Ok(rc as u32);
                }
                let err = Error::last_os_error();
                if err.raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                return Err(err).context("io_uring_enter failed");
            }
        }

        fn pop_cqe(&mut self) -> Option<IoUringCqe16> {
            let head_ptr = self.cq.at::<AtomicU32>(self.cq_off.head as usize);
            let tail_ptr = self.cq.at::<AtomicU32>(self.cq_off.tail as usize);
            let mask = unsafe { *self.cq.at::<u32>(self.cq_off.ring_mask as usize) };

            let head = unsafe { (*head_ptr).load(Relaxed) };
            let tail = unsafe { (*tail_ptr).load(Acquire) };
            if head == tail {
                return None;
            }
            let idx = (head & mask) as usize;
            let cqe = unsafe { *self.cq.at::<IoUringCqe16>(self.cq_off.cqes as usize + idx * self.cqe_stride) };
            unsafe {
                (*head_ptr).store(head.wrapping_add(1), Release);
            }
            Some(cqe)
        }
    }

    fn pod_bytes<T: Copy>(value: &T) -> &[u8] {
        // The kernel command structs are padding-free `repr(C)` values, so every byte is initialized.
        unsafe { std::slice::from_raw_parts((value as *const T).cast(), size_of::<T>()) }
    }

    /// Command opcodes in one of the two encodings the driver accepts.
    #[derive(Clone, Copy)]
    struct UblkOps {
        add: u32,
        set_params: u32,
        start: u32,
        stop: u32,
        del: u32,
        fetch: u32,
        commit: u32,
    }

    const IOCTL_OPS: UblkOps = UblkOps {
        add: UBLK_U_CMD_ADD_DEV,
        set_params: UBLK_U_CMD_SET_PARAMS,
        start: UBLK_U_CMD_START_DEV,
        stop: UBLK_U_CMD_STOP_DEV,
        del: UBLK_U_CMD_DEL_DEV,
        fetch: UBLK_U_IO_FETCH_REQ,
        commit: UBLK_U_IO_COMMIT_AND_FETCH_REQ,
    };
    /// Legacy raw opcodes of Linux 6.0-6.4 drivers without `UBLK_F_CMD_IOCTL_ENCODE`.
    const RAW_OPS: UblkOps = UblkOps {
        add: UBLK_CMD_ADD_DEV,
        set_params: UBLK_CMD_SET_PARAMS,
        start: UBLK_CMD_START_DEV,
        stop: UBLK_CMD_STOP_DEV,
        del: UBLK_CMD_DEL_DEV,
        fetch: UBLK_IO_FETCH_REQ,
        commit: UBLK_IO_COMMIT_AND_FETCH_REQ,
    };

    /// `/dev/ublk-control` handle bound to one device id.
    struct UblkCtrl {
        file: File,
        ring: RawRing,
        ops: UblkOps,
        dev_id: u32,
    }

    impl UblkCtrl {
        /// Send `op` for this device; `cmd` carries only the operation-specific payload fields.
        fn send(&mut self, op: u32, cmd: UblksrvCtrlCmd) -> Result<()> {
            let cmd = UblksrvCtrlCmd { dev_id: self.dev_id, queue_id: u16::MAX, ..cmd };
            self.ring.push_uring_cmd(self.file.as_raw_fd(), op, 1, pod_bytes(&cmd))?;
            self.ring.enter(1, 1, IORING_ENTER_GETEVENTS)?;
            let cqe = self.ring.pop_cqe().ok_or_else(|| anyhow!("missing io_uring CQE for ublk control command"))?;
            if cqe.res < 0 {
                return Err(std::io::Error::from_raw_os_error(-cqe.res))
                    .with_context(|| format!("ublk control cmd {op:#x} failed"));
            }
            Ok(())
        }

        /// Register a device and learn its id, retrying with raw opcodes when the driver answers `EINVAL`.
        fn add_device() -> Result<Self> {
            let file = open_rw(UBLK_CTRL_DEV)?;
            let mut ctrl = Self { file, ring: RawRing::new(8, true)?, ops: IOCTL_OPS, dev_id: u32::MAX };
            let mut info = UblksrvCtrlDevInfo {
                nr_hw_queues: 1,
                queue_depth: DEFAULT_QUEUE_DEPTH,
                max_io_buf_bytes: DEFAULT_MAX_IO_BUF_BYTES,
                dev_id: u32::MAX,
                flags: UBLK_F_URING_CMD_COMP_IN_TASK | UBLK_F_CMD_IOCTL_ENCODE,
                ..UblksrvCtrlDevInfo::default()
            };
            if let Err(first_err) = ctrl.send(ctrl.ops.add, payload_cmd(&mut info)) {
                let is_einval = first_err
                    .chain()
                    .filter_map(|c| c.downcast_ref::<std::io::Error>())
                    .any(|e| e.raw_os_error() == Some(libc::EINVAL));
                if !is_einval {
                    return Err(first_err);
                }
                ctrl.ops = RAW_OPS;
                info.flags = UBLK_F_URING_CMD_COMP_IN_TASK;
                info.dev_id = u32::MAX;
                ctrl.send(ctrl.ops.add, payload_cmd(&mut info))?;
            }
            ctrl.dev_id = info.dev_id;
            Ok(ctrl)
        }

        fn delete_device(&mut self) {
            let _ = self.send(self.ops.del, UblksrvCtrlCmd::default());
        }
    }

    /// Control command whose payload is the in/out kernel struct `value`.
    fn payload_cmd<T>(value: &mut T) -> UblksrvCtrlCmd {
        UblksrvCtrlCmd { len: size_of::<T>() as u16, addr: value as *mut T as u64, ..UblksrvCtrlCmd::default() }
    }

    fn open_rw(path: &str) -> Result<File> {
        OpenOptions::new().read(true).write(true).open(path).with_context(|| format!("open {path}"))
    }

    /// Queue 0 of a `ublk` device. Fields drop in declaration order: the kernel copies into
    /// `bufs` and `efd_val` until the ring and `/dev/ublkcN` are closed, so they must stay last.
    struct IoQueue {
        ring: RawRing,
        descs: Mapping,
        char_file: File,
        bufs: Vec<Vec<u8>>,
        efd_val: Box<u64>,
    }

    impl IoQueue {
        /// Map the descriptor ring and queue one fetch command per tag.
        fn open(char_file: File, fetch_op: u32) -> Result<Self> {
            let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) }.max(4096) as usize;
            let depth = DEFAULT_QUEUE_DEPTH as usize;
            let desc_len = (depth * size_of::<UblksrvIoDesc>()).next_multiple_of(page_size);
            let descs = Mapping::new(
                &char_file,
                desc_len,
                libc::PROT_READ,
                UBLKSRV_CMD_BUF_OFFSET as libc::off_t,
                "mmap ublkc io descriptors",
            )?;
            let ring = RawRing::new((depth as u32) * 2, false)?;
            // One zeroed allocation per tag keeps the pages untouched until the first request uses them.
            let bufs = (0..depth).map(|_| vec![0u8; DEFAULT_MAX_IO_BUF_BYTES as usize]).collect();
            let mut queue = Self { ring, descs, char_file, bufs, efd_val: Box::new(0u64) };
            for tag in 0..depth {
                queue.push(fetch_op, tag, 0)?;
            }
            let mut rem = depth as u32;
            while rem > 0 {
                let submitted = queue.ring.enter(rem, 0, 0)?;
                if submitted == 0 {
                    bail!("io_uring_enter made no progress submitting ublk fetch queue");
                }
                rem = rem.saturating_sub(submitted);
            }
            Ok(queue)
        }

        fn push(&mut self, op: u32, tag: usize, result: i32) -> Result<()> {
            let io_cmd = UblksrvIoCmd { q_id: 0, tag: tag as u16, result, addr: self.bufs[tag].as_mut_ptr() as u64 };
            self.ring.push_uring_cmd(self.char_file.as_raw_fd(), op, tag as u64, pod_bytes(&io_cmd))
        }

        fn submit_all(&mut self, to_submit: &mut u32) -> bool {
            while *to_submit > 0 {
                match self.ring.enter(*to_submit, 0, 0) {
                    Ok(0) | Err(_) => return false,
                    Ok(n) => *to_submit = to_submit.saturating_sub(n),
                }
            }
            true
        }

        fn serve(&mut self, backend: &dyn BlockBackend, commit_op: u32, stop: &AtomicBool) {
            use std::collections::VecDeque;
            use std::sync::{Condvar, Mutex};
            let (mut to_submit, mut worker_inflight) = (0u32, 0usize);
            let efd_ptr = (&mut *self.efd_val as *mut u64).cast();
            let efd_raw = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC) };
            let efd = (efd_raw >= 0).then(|| unsafe { OwnedFd::from_raw_fd(efd_raw) });
            let (work, done) = (
                (Mutex::new((VecDeque::<(usize, UblksrvIoDesc, usize, usize)>::new(), false)), Condvar::new()),
                (Mutex::new(Vec::<(usize, i32)>::new()), Condvar::new()),
            );
            let (wref, dref, efd_fd) = (&work, &done, efd.as_ref().map(AsRawFd::as_raw_fd));
            fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
                unpoison(m.lock())
            }
            thread::scope(|sc| {
                struct StopWorkers<'a>(&'a (Mutex<(VecDeque<(usize, UblksrvIoDesc, usize, usize)>, bool)>, Condvar));
                impl Drop for StopWorkers<'_> {
                    fn drop(&mut self) {
                        lock(&(self.0).0).1 = true;
                        (self.0).1.notify_all();
                    }
                }
                let _stop_workers = StopWorkers(wref);
                if let Some(wfd) = efd_fd {
                    for _ in 0..READ_WORKERS {
                        sc.spawn(move || {
                            loop {
                                let job = {
                                    let mut g = lock(&wref.0);
                                    while g.0.is_empty() && !g.1 {
                                        g = unpoison(wref.1.wait(g));
                                    }
                                    match g.0.pop_front() {
                                        Some(j) => j,
                                        None => break,
                                    }
                                };
                                let (tag, desc, addr, len) = job;
                                // SAFETY: each in-flight tag exclusively owns its fixed buffer until committed.
                                let res = catch_unwind(AssertUnwindSafe(|| {
                                    handle_ublk_io_request(backend, &desc, unsafe {
                                        std::slice::from_raw_parts_mut(addr as *mut u8, len)
                                    })
                                }))
                                .unwrap_or(-libc::EIO);
                                lock(&dref.0).push((tag, res));
                                dref.1.notify_all();
                                let one = 1u64;
                                unsafe {
                                    libc::write(wfd, (&one as *const u64).cast(), 8);
                                }
                            }
                        });
                    }
                }
                let mut efd_armed = false;
                if let Some(rfd) = efd_fd
                    && self.ring.push_read(rfd, efd_ptr, 8, EVENTFD_TAG).is_ok()
                {
                    to_submit += 1;
                    efd_armed = true;
                }
                let drain_done = |s: &mut Self, inf: &mut usize, sub: &mut u32, wait: bool| {
                    let mut g = lock(&done.0);
                    if wait {
                        while g.is_empty() {
                            g = unpoison(done.1.wait(g));
                        }
                    }
                    for (dt, res) in std::mem::take(&mut *g) {
                        *inf = inf.saturating_sub(1);
                        if s.push(commit_op, dt, res).is_ok() {
                            *sub += 1;
                        }
                    }
                };
                loop {
                    let Ok(submitted) = self.ring.enter(to_submit, 1, IORING_ENTER_GETEVENTS) else { break };
                    if to_submit > 0 && submitted == 0 {
                        break;
                    }
                    to_submit = to_submit.saturating_sub(submitted);
                    let mut aborted = false;
                    while let Some(cqe) = self.ring.pop_cqe() {
                        if cqe.user_data == EVENTFD_TAG {
                            efd_armed = false;
                            drain_done(self, &mut worker_inflight, &mut to_submit, false);
                            if let Some(rfd) = efd_fd
                                && (cqe.res >= 0 || cqe.res == -libc::EINTR)
                                && (worker_inflight > 0 || !stop.load(Relaxed))
                                && self.ring.push_read(rfd, efd_ptr, 8, EVENTFD_TAG).is_ok()
                            {
                                to_submit += 1;
                                efd_armed = true;
                            } else if worker_inflight > 0 {
                                // Notification failed while worker reads are in flight: drain synchronously
                                // rather than waiting forever for an eventfd CQE that cannot arrive.
                                while worker_inflight > 0 {
                                    drain_done(self, &mut worker_inflight, &mut to_submit, true);
                                }
                            }
                            continue;
                        }
                        if cqe.res < 0 || stop.load(Relaxed) {
                            aborted = true;
                            continue;
                        }
                        let tag = cqe.user_data as usize;
                        if tag >= self.bufs.len() {
                            continue;
                        }
                        let desc = unsafe { *self.descs.at::<UblksrvIoDesc>(0).add(tag) };
                        if efd_armed && desc.op() == UBLK_IO_OP_READ {
                            lock(&work.0).0.push_back((tag, desc, self.bufs[tag].as_mut_ptr() as usize, self.bufs[tag].len()));
                            work.1.notify_one();
                            worker_inflight += 1;
                            continue;
                        }
                        while worker_inflight > 0 {
                            drain_done(self, &mut worker_inflight, &mut to_submit, true);
                        }
                        let result =
                            catch_unwind(AssertUnwindSafe(|| handle_ublk_io_request(backend, &desc, &mut self.bufs[tag])))
                                .unwrap_or(-libc::EIO);
                        if self.push(commit_op, tag, result).is_ok() {
                            to_submit += 1;
                        }
                    }
                    if aborted {
                        while worker_inflight > 0 {
                            drain_done(self, &mut worker_inflight, &mut to_submit, true);
                            if !self.submit_all(&mut to_submit) {
                                break;
                            }
                        }
                        // Flush any commits already queued before `aborted` (even if worker_inflight == 0).
                        let _ = self.submit_all(&mut to_submit);
                        break;
                    }
                }
            });
        }
    }

    pub(super) struct LinuxUblkInner {
        ctrl: UblkCtrl,
        stop_flag: Arc<AtomicBool>,
        io_thread: Option<JoinHandle<()>>,
    }

    impl LinuxUblkInner {
        pub(super) fn stop(&mut self) {
            self.stop_flag.store(true, SeqCst);
            let _ = self.ctrl.send(self.ctrl.ops.stop, UblksrvCtrlCmd::default());
            self.join_io_thread();
            self.ctrl.delete_device();
        }

        /// Undo a failed start: deleting the device makes a running IO thread exit.
        fn abort_start(&mut self) {
            self.stop_flag.store(true, SeqCst);
            self.ctrl.delete_device();
            self.join_io_thread();
        }

        fn join_io_thread(&mut self) {
            if let Some(t) = self.io_thread.take() {
                let _ = t.join();
            }
        }

        /// Configure the device, start its IO thread and bring the block device online.
        fn bring_up(&mut self, backend: Arc<dyn BlockBackend>) -> Result<()> {
            let ops = self.ctrl.ops;
            let mut params = UblkParams::for_backend(backend.total_bytes(), backend.read_only(), DEFAULT_MAX_IO_BUF_BYTES);
            self.ctrl.send(ops.set_params, payload_cmd(&mut params))?;
            let char_file = open_rw(&format!("/dev/ublkc{}", self.ctrl.dev_id))?;

            let stop = self.stop_flag.clone();
            let (ready_tx, ready_rx) = mpsc::channel::<Result<()>>();
            self.io_thread = Some(thread::Builder::new().name(format!("layr-ublk-q0-{}", self.ctrl.dev_id)).spawn(
                move || match IoQueue::open(char_file, ops.fetch) {
                    Ok(mut queue) => {
                        let _ = ready_tx.send(Ok(()));
                        queue.serve(backend.as_ref(), ops.commit, &stop);
                    }
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                    }
                },
            )?);
            ready_rx.recv().unwrap_or_else(|_| Err(anyhow!("ublk IO worker exited before queue initialization")))?;

            let pid = unsafe { libc::getpid() } as u64;
            self.ctrl.send(ops.start, UblksrvCtrlCmd { data: [pid], ..UblksrvCtrlCmd::default() })
        }
    }

    pub(super) fn start_linux_ublk(backend: Arc<dyn BlockBackend>) -> Result<UblkServer> {
        let mut inner =
            LinuxUblkInner { ctrl: UblkCtrl::add_device()?, stop_flag: Arc::new(AtomicBool::new(false)), io_thread: None };
        if let Err(e) = inner.bring_up(backend) {
            inner.abort_start();
            return Err(e);
        }

        let dev_id = inner.ctrl.dev_id;
        let dev_path = PathBuf::from(format!("/dev/ublkb{dev_id}"));
        for _ in 0..50 {
            if dev_path.exists() {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        let _ = fs::write(format!("/sys/block/ublkb{dev_id}/queue/read_ahead_kb"), "1024\n");
        Ok(UblkServer { dev_id, dev_path, inner: Some(inner) })
    }

    impl UblkServer {
        pub fn start(backend: Arc<dyn BlockBackend>) -> Result<Self> {
            start_linux_ublk(backend)
        }

        pub fn stop(&mut self) {
            if let Some(mut inner) = self.inner.take() {
                inner.stop();
            }
        }
    }

    impl Drop for UblkServer {
        fn drop(&mut self) {
            self.stop();
        }
    }

    #[cfg(test)]
    mod serve_panic_tests {
        use super::*;

        struct PanicBackend(bool);
        impl BlockBackend for PanicBackend {
            fn total_bytes(&self) -> u64 {
                1 << 20
            }
            fn read_only(&self) -> bool {
                false
            }
            fn read_at(&self, _: u64, b: &mut [u8]) -> Result<()> {
                if self.0 {
                    panic!("read panic");
                }
                b.fill(1);
                Ok(())
            }
            fn write_at(&self, _: u64, _: &[u8]) -> Result<()> {
                if !self.0 {
                    panic!("write panic");
                }
                Ok(())
            }
            fn flush(&self) -> Result<()> {
                Ok(())
            }
            fn runtime_handle(&self) -> Option<tokio::runtime::Handle> {
                None
            }
        }

        fn run_single_op_panic_test(op: u8, panic_on_read: bool) {
            let f = File::from(unsafe { OwnedFd::from_raw_fd(libc::memfd_create(c"ublk-t".as_ptr(), 0)) });
            f.set_len(4096).unwrap();
            let d = UblksrvIoDesc { op_flags: op as u32, nr_sectors: 8, start_sector: 0, addr: 0 };
            std::os::unix::fs::FileExt::write_all_at(&f, pod_bytes(&d), 0).unwrap();
            let descs = Mapping::new(&f, 4096, libc::PROT_READ, 0, "memfd").unwrap();
            let mut ring = RawRing::new(8, false).expect("io_uring");
            ring.push_sqe(|_, b| {
                b.opcode = 0;
                b.user_data = 0;
            })
            .unwrap();
            ring.enter(1, 0, 0).unwrap();
            let mut q = IoQueue { ring, descs, char_file: f, bufs: vec![vec![0u8; 4096]], efd_val: Box::new(0u64) };
            let (tx, rx) = mpsc::channel();
            thread::spawn(move || {
                let stop = AtomicBool::new(false);
                let res = catch_unwind(AssertUnwindSafe(|| {
                    q.serve(&PanicBackend(panic_on_read), UBLK_U_IO_COMMIT_AND_FETCH_REQ, &stop)
                }));
                let _ = tx.send(res.is_ok());
            });
            let ok = rx.recv_timeout(Duration::from_secs(8)).expect("queue thread must not wedge on backend panic");
            assert!(ok, "serve() must catch backend panics internally instead of unwinding");
        }

        #[test]
        fn read_and_write_panics_do_not_wedge_ublk_queue_thread() {
            run_single_op_panic_test(UBLK_IO_OP_READ, true);
            run_single_op_panic_test(UBLK_IO_OP_WRITE, false);
        }
    }
}

#[cfg(not(target_os = "linux"))]
impl UblkServer {
    pub fn start(_backend: Arc<dyn BlockBackend>) -> Result<Self> {
        Err(anyhow::Error::new(std::io::Error::from(std::io::ErrorKind::Unsupported))
            .context("kernel ublk block device requires Linux 6.0+ with ublk_drv"))
    }

    pub fn stop(&mut self) {}
}
