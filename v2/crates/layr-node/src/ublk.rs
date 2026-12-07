//! Pure-Rust Linux `ublk` (`io_uring` `IORING_OP_URING_CMD`) userspace block device backend
//! and `BlockBackendMode` selection (`auto` | `ublk` | `nbd`).
//!
//! On Linux 6.0+ nodes with `ublk_drv` (`/dev/ublk-control`), `UblkServer` creates a
//! `/dev/ublkb<id>` block device served over `io_uring` shared memory rings (`UblksrvIoDesc`
//! + `UblksrvIoCmd`) without NBD socket copies. When `/dev/ublk-control` is absent or the
//! container lacks `CAP_SYS_ADMIN` / `io_uring` syscalls (`ENOSYS`/`EPERM`/`ENOENT`), callers
//! fall back cleanly to [`crate::nbd::NbdServer`].

use crate::block_store::BlockBackend;
use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use std::fmt;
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
    #[cfg(target_os = "linux")]
    {
        Path::new(UBLK_CTRL_DEV).exists()
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

/// Resolve `BlockBackendMode::Auto` to a concrete backend (`Ublk` if available, else `Nbd`).
pub fn resolve_block_backend(requested: BlockBackendMode) -> BlockBackendMode {
    resolve_block_backend_with(requested, ublk_available())
}

pub(crate) fn resolve_block_backend_with(
    requested: BlockBackendMode,
    has_ublk: bool,
) -> BlockBackendMode {
    match requested {
        BlockBackendMode::Auto => {
            if has_ublk {
                BlockBackendMode::Ublk
            } else {
                BlockBackendMode::Nbd
            }
        }
        BlockBackendMode::Ublk => BlockBackendMode::Ublk,
        BlockBackendMode::Nbd => BlockBackendMode::Nbd,
    }
}

/// Returns `true` if `err` indicates `ublk` is unavailable or disallowed in this kernel/container
/// (`ENOSYS`, `EPERM`, `EACCES`, `ENOENT`, `ENODEV`) and the daemon should fall back to NBD.
pub fn is_ublk_fallback_error(err: &anyhow::Error) -> bool {
    for cause in err.chain() {
        if let Some(io_err) = cause.downcast_ref::<std::io::Error>() {
            if let Some(code) = io_err.raw_os_error() {
                if matches!(
                    code,
                    libc::ENOSYS | libc::EPERM | libc::EACCES | libc::ENOENT | libc::ENODEV
                ) {
                    return true;
                }
            }
            if matches!(
                io_err.kind(),
                std::io::ErrorKind::NotFound
                    | std::io::ErrorKind::PermissionDenied
                    | std::io::ErrorKind::Unsupported
            ) {
                return true;
            }
        }
    }
    false
}

// =============================================================================
// Linux kernel `include/uapi/linux/ublk_cmd.h` UAPI definitions
// =============================================================================

pub const UBLK_CTRL_DEV: &str = "/dev/ublk-control";

const IOC_READ: u32 = 2;
const IOC_WRITE: u32 = 1;
const IOC_RDWR: u32 = IOC_READ | IOC_WRITE;

const fn ublk_ioc(dir: u32, nr: u32, size: usize) -> u32 {
    ((dir & 0x3) << 30) | (((size as u32) & 0x3fff) << 16) | ((b'u' as u32) << 8) | (nr & 0xff)
}

// Raw control command numbers (Linux 6.0+)
pub const UBLK_CMD_GET_QUEUE_AFFINITY: u32 = 0x01;
pub const UBLK_CMD_GET_DEV_INFO: u32 = 0x02;
pub const UBLK_CMD_ADD_DEV: u32 = 0x04;
pub const UBLK_CMD_DEL_DEV: u32 = 0x05;
pub const UBLK_CMD_START_DEV: u32 = 0x06;
pub const UBLK_CMD_STOP_DEV: u32 = 0x07;
pub const UBLK_CMD_SET_PARAMS: u32 = 0x08;
pub const UBLK_CMD_GET_PARAMS: u32 = 0x09;

// Ioctl-encoded control command opcodes (`_IOR`/`_IOWR('u', nr, struct ublksrv_ctrl_cmd)`)
pub const UBLK_U_CMD_GET_DEV_INFO: u32 = ublk_ioc(
    IOC_READ,
    UBLK_CMD_GET_DEV_INFO,
    std::mem::size_of::<UblksrvCtrlCmd>(),
);
pub const UBLK_U_CMD_ADD_DEV: u32 = ublk_ioc(
    IOC_RDWR,
    UBLK_CMD_ADD_DEV,
    std::mem::size_of::<UblksrvCtrlCmd>(),
);
pub const UBLK_U_CMD_DEL_DEV: u32 = ublk_ioc(
    IOC_RDWR,
    UBLK_CMD_DEL_DEV,
    std::mem::size_of::<UblksrvCtrlCmd>(),
);
pub const UBLK_U_CMD_START_DEV: u32 = ublk_ioc(
    IOC_RDWR,
    UBLK_CMD_START_DEV,
    std::mem::size_of::<UblksrvCtrlCmd>(),
);
pub const UBLK_U_CMD_STOP_DEV: u32 = ublk_ioc(
    IOC_RDWR,
    UBLK_CMD_STOP_DEV,
    std::mem::size_of::<UblksrvCtrlCmd>(),
);
pub const UBLK_U_CMD_SET_PARAMS: u32 = ublk_ioc(
    IOC_RDWR,
    UBLK_CMD_SET_PARAMS,
    std::mem::size_of::<UblksrvCtrlCmd>(),
);
pub const UBLK_U_CMD_GET_PARAMS: u32 = ublk_ioc(
    IOC_READ,
    UBLK_CMD_GET_PARAMS,
    std::mem::size_of::<UblksrvCtrlCmd>(),
);

// IO command opcodes
pub const UBLK_IO_FETCH_REQ: u32 = 0x20;
pub const UBLK_IO_COMMIT_AND_FETCH_REQ: u32 = 0x21;
pub const UBLK_IO_NEED_GET_DATA: u32 = 0x22;

pub const UBLK_U_IO_FETCH_REQ: u32 = ublk_ioc(
    IOC_RDWR,
    UBLK_IO_FETCH_REQ,
    std::mem::size_of::<UblksrvIoCmd>(),
);
pub const UBLK_U_IO_COMMIT_AND_FETCH_REQ: u32 = ublk_ioc(
    IOC_RDWR,
    UBLK_IO_COMMIT_AND_FETCH_REQ,
    std::mem::size_of::<UblksrvIoCmd>(),
);

// IO operation codes (low byte of `UblksrvIoDesc::op_flags`)
pub const UBLK_IO_OP_READ: u8 = 0;
pub const UBLK_IO_OP_WRITE: u8 = 1;
pub const UBLK_IO_OP_FLUSH: u8 = 2;
pub const UBLK_IO_OP_DISCARD: u8 = 3;
pub const UBLK_IO_OP_WRITE_SAME: u8 = 4;
pub const UBLK_IO_OP_WRITE_ZEROES: u8 = 5;

// Device & parameter flags
pub const UBLK_F_SUPPORT_ZERO_COPY: u64 = 1 << 0;
pub const UBLK_F_URING_CMD_COMP_IN_TASK: u64 = 1 << 1;
pub const UBLK_F_CMD_IOCTL_ENCODE: u64 = 1 << 6;

pub const UBLK_PARAM_TYPE_BASIC: u32 = 1 << 0;
pub const UBLK_ATTR_READ_ONLY: u32 = 1 << 0;
pub const UBLK_ATTR_VOLATILE_CACHE: u32 = 1 << 2;

pub const UBLK_IO_RES_OK: i32 = 0;
pub const UBLK_IO_RES_ABORT: i32 = -libc::ENODEV;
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
        let attrs = if read_only {
            UBLK_ATTR_READ_ONLY
        } else {
            UBLK_ATTR_VOLATILE_CACHE
        };
        Self {
            len: std::mem::size_of::<Self>() as u32,
            types: UBLK_PARAM_TYPE_BASIC,
            basic: UblkParamBasic {
                attrs,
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
pub fn handle_ublk_io_request(
    backend: &dyn BlockBackend,
    desc: &UblksrvIoDesc,
    buf: &mut [u8],
) -> i32 {
    let op = desc.op();
    let offset = desc.offset_bytes();
    let len = desc.len_bytes();

    match op {
        UBLK_IO_OP_READ => {
            if len > buf.len() {
                return -libc::EINVAL;
            }
            match backend.read_at(offset, &mut buf[..len]) {
                Ok(()) => len as i32,
                Err(_) => -libc::EIO,
            }
        }
        UBLK_IO_OP_WRITE => {
            if backend.read_only() {
                return -libc::EROFS;
            }
            if len > buf.len() {
                return -libc::EINVAL;
            }
            match backend.write_at(offset, &buf[..len]) {
                Ok(()) => len as i32,
                Err(_) => -libc::EIO,
            }
        }
        UBLK_IO_OP_FLUSH => match backend.flush() {
            Ok(()) => UBLK_IO_RES_OK,
            Err(_) => -libc::EIO,
        },
        UBLK_IO_OP_DISCARD | UBLK_IO_OP_WRITE_ZEROES => UBLK_IO_RES_OK,
        _ => -libc::ENOTSUP,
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
    use anyhow::{anyhow, Context};
    use std::fs::{self, File, OpenOptions};
    use std::os::unix::io::{AsRawFd, FromRawFd, OwnedFd};
    use std::ptr;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use std::sync::mpsc;
    use std::thread::{self, JoinHandle};
    use std::time::Duration;

    const SYS_IO_URING_SETUP: libc::c_long = 425;
    const SYS_IO_URING_ENTER: libc::c_long = 426;

    const IORING_SETUP_SQE128: u32 = 1 << 10;
    const IORING_SETUP_CQE32: u32 = 1 << 11;
    const IORING_ENTER_GETEVENTS: u32 = 1 << 0;
    const IORING_OP_URING_CMD: u8 = 46;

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

    struct RawRing {
        fd: OwnedFd,
        sq_ptr: *mut u8,
        sq_len: usize,
        cq_ptr: *mut u8,
        cq_len: usize,
        sqes_ptr: *mut u8,
        sqes_len: usize,
        sq_off: IoSqringOffsets,
        cq_off: IoCqringOffsets,
        sqe_stride: usize,
        cqe_stride: usize,
    }

    // RawRing owns exclusively mapped kernel ring pointers; all mutating methods require `&mut self`.
    unsafe impl Send for RawRing {}
    unsafe impl Sync for RawRing {}

    impl RawRing {
        fn new(entries: u32, sqe128: bool, cqe32: bool) -> Result<Self> {
            let mut params = IoUringParams::default();
            if sqe128 {
                params.flags |= IORING_SETUP_SQE128;
            }
            if cqe32 {
                params.flags |= IORING_SETUP_CQE32;
            }
            let fd_raw = unsafe {
                libc::syscall(
                    SYS_IO_URING_SETUP,
                    entries as libc::c_uint,
                    &mut params as *mut IoUringParams,
                )
            };
            if fd_raw < 0 {
                return Err(std::io::Error::last_os_error()).context("io_uring_setup failed");
            }
            let fd = unsafe { OwnedFd::from_raw_fd(fd_raw as i32) };

            let sqe_stride = if sqe128 {
                std::mem::size_of::<IoUringSqe128>()
            } else {
                std::mem::size_of::<IoUringSqe64>()
            };
            let cqe_stride = if cqe32 {
                std::mem::size_of::<IoUringCqe32>()
            } else {
                std::mem::size_of::<IoUringCqe16>()
            };

            let sq_len =
                params.sq_off.array as usize + (params.sq_entries as usize) * std::mem::size_of::<u32>();
            let cq_len = params.cq_off.cqes as usize + (params.cq_entries as usize) * cqe_stride;
            let sqes_len = (params.sq_entries as usize) * sqe_stride;

            let map_ring = |len: usize, off: libc::off_t| -> Result<*mut u8> {
                let p = unsafe {
                    libc::mmap(
                        ptr::null_mut(),
                        len,
                        libc::PROT_READ | libc::PROT_WRITE,
                        libc::MAP_SHARED | libc::MAP_POPULATE,
                        fd.as_raw_fd(),
                        off,
                    )
                };
                if p == libc::MAP_FAILED {
                    return Err(std::io::Error::last_os_error()).context("mmap io_uring");
                }
                Ok(p as *mut u8)
            };

            let sq_ptr = map_ring(sq_len, IORING_OFF_SQ_RING)?;
            let cq_ptr = match map_ring(cq_len, IORING_OFF_CQ_RING) {
                Ok(p) => p,
                Err(e) => {
                    unsafe {
                        libc::munmap(sq_ptr as *mut libc::c_void, sq_len);
                    }
                    return Err(e);
                }
            };
            let sqes_ptr = match map_ring(sqes_len, IORING_OFF_SQES) {
                Ok(p) => p,
                Err(e) => {
                    unsafe {
                        libc::munmap(cq_ptr as *mut libc::c_void, cq_len);
                        libc::munmap(sq_ptr as *mut libc::c_void, sq_len);
                    }
                    return Err(e);
                }
            };

            Ok(Self {
                fd,
                sq_ptr,
                sq_len,
                cq_ptr,
                cq_len,
                sqes_ptr,
                sqes_len,
                sq_off: params.sq_off,
                cq_off: params.cq_off,
                sqe_stride,
                cqe_stride,
            })
        }

        fn push_uring_cmd(&mut self, fd: i32, cmd_op: u32, user_data: u64, cmd_bytes: &[u8]) -> Result<()> {
            let tail_ptr = unsafe { self.sq_ptr.add(self.sq_off.tail as usize) as *const AtomicU32 };
            let head_ptr = unsafe { self.sq_ptr.add(self.sq_off.head as usize) as *const AtomicU32 };
            let mask = unsafe { *(self.sq_ptr.add(self.sq_off.ring_mask as usize) as *const u32) };
            let entries = unsafe { *(self.sq_ptr.add(self.sq_off.ring_entries as usize) as *const u32) };

            let tail = unsafe { (*tail_ptr).load(Ordering::Relaxed) };
            let head = unsafe { (*head_ptr).load(Ordering::Acquire) };
            if tail.wrapping_sub(head) >= entries {
                bail!("io_uring submission queue full");
            }
            let idx = (tail & mask) as usize;
            let sqe_slot = unsafe { self.sqes_ptr.add(idx * self.sqe_stride) };
            unsafe {
                ptr::write_bytes(sqe_slot, 0, self.sqe_stride);
                let base = &mut *(sqe_slot as *mut IoUringSqe64);
                base.opcode = IORING_OP_URING_CMD;
                base.fd = fd;
                base.cmd_op = cmd_op;
                base.user_data = user_data;
                let max_cmd = self.sqe_stride.saturating_sub(48);
                let copy_len = cmd_bytes.len().min(max_cmd);
                ptr::copy_nonoverlapping(cmd_bytes.as_ptr(), sqe_slot.add(48), copy_len);

                let array_ptr = self.sq_ptr.add(self.sq_off.array as usize) as *mut u32;
                *array_ptr.add(idx) = idx as u32;
                (*tail_ptr).store(tail.wrapping_add(1), Ordering::Release);
            }
            Ok(())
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
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                return Err(err).context("io_uring_enter failed");
            }
        }

        fn pop_cqe(&mut self) -> Option<IoUringCqe16> {
            let head_ptr = unsafe { self.cq_ptr.add(self.cq_off.head as usize) as *const AtomicU32 };
            let tail_ptr = unsafe { self.cq_ptr.add(self.cq_off.tail as usize) as *const AtomicU32 };
            let mask = unsafe { *(self.cq_ptr.add(self.cq_off.ring_mask as usize) as *const u32) };

            let head = unsafe { (*head_ptr).load(Ordering::Relaxed) };
            let tail = unsafe { (*tail_ptr).load(Ordering::Acquire) };
            if head == tail {
                return None;
            }
            let idx = (head & mask) as usize;
            let cqe_ptr = unsafe {
                self.cq_ptr
                    .add(self.cq_off.cqes as usize + idx * self.cqe_stride)
                    as *const IoUringCqe16
            };
            let cqe = unsafe { *cqe_ptr };
            unsafe {
                (*head_ptr).store(head.wrapping_add(1), Ordering::Release);
            }
            Some(cqe)
        }
    }

    impl Drop for RawRing {
        fn drop(&mut self) {
            unsafe {
                libc::munmap(self.sqes_ptr as *mut libc::c_void, self.sqes_len);
                libc::munmap(self.cq_ptr as *mut libc::c_void, self.cq_len);
                libc::munmap(self.sq_ptr as *mut libc::c_void, self.sq_len);
            }
        }
    }

    fn send_ctrl_cmd(
        ring: &mut RawRing,
        ctrl_fd: i32,
        cmd_op: u32,
        cmd: &UblksrvCtrlCmd,
    ) -> Result<i32> {
        let bytes = unsafe {
            std::slice::from_raw_parts(
                cmd as *const UblksrvCtrlCmd as *const u8,
                std::mem::size_of::<UblksrvCtrlCmd>(),
            )
        };
        ring.push_uring_cmd(ctrl_fd, cmd_op, 1, bytes)?;
        ring.enter(1, 1, IORING_ENTER_GETEVENTS)?;
        let cqe = ring
            .pop_cqe()
            .ok_or_else(|| anyhow!("missing io_uring CQE for ublk control command"))?;
        if cqe.res < 0 {
            return Err(std::io::Error::from_raw_os_error(-cqe.res))
                .with_context(|| format!("ublk control cmd {cmd_op:#x} failed"));
        }
        Ok(cqe.res)
    }

    pub(super) struct LinuxUblkInner {
        ctrl_file: File,
        ctrl_ring: RawRing,
        use_ioctl_encode: bool,
        dev_id: u32,
        stop_flag: Arc<AtomicBool>,
        io_thread: Option<JoinHandle<()>>,
    }

    impl LinuxUblkInner {
        pub(super) fn stop(&mut self) {
            self.stop_flag.store(true, Ordering::SeqCst);
            let stop_op = if self.use_ioctl_encode {
                UBLK_U_CMD_STOP_DEV
            } else {
                UBLK_CMD_STOP_DEV
            };
            let del_op = if self.use_ioctl_encode {
                UBLK_U_CMD_DEL_DEV
            } else {
                UBLK_CMD_DEL_DEV
            };
            let cmd = UblksrvCtrlCmd {
                dev_id: self.dev_id,
                queue_id: u16::MAX,
                ..UblksrvCtrlCmd::default()
            };
            let _ = send_ctrl_cmd(&mut self.ctrl_ring, self.ctrl_file.as_raw_fd(), stop_op, &cmd);
            if let Some(t) = self.io_thread.take() {
                let _ = t.join();
            }
            let _ = send_ctrl_cmd(&mut self.ctrl_ring, self.ctrl_file.as_raw_fd(), del_op, &cmd);
        }
    }

    pub(super) fn start_linux_ublk(backend: Arc<dyn BlockBackend>) -> Result<UblkServer> {
        let ctrl_file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(UBLK_CTRL_DEV)
            .with_context(|| format!("open {UBLK_CTRL_DEV}"))?;
        let mut ctrl_ring = RawRing::new(8, true, true)?;

        let queue_depth = DEFAULT_QUEUE_DEPTH;
        let max_io_buf_bytes = DEFAULT_MAX_IO_BUF_BYTES;

        let mut dev_info = UblksrvCtrlDevInfo {
            nr_hw_queues: 1,
            queue_depth,
            max_io_buf_bytes,
            dev_id: u32::MAX,
            flags: UBLK_F_URING_CMD_COMP_IN_TASK | UBLK_F_CMD_IOCTL_ENCODE,
            ..UblksrvCtrlDevInfo::default()
        };

        let mut use_ioctl_encode = true;
        let add_cmd = UblksrvCtrlCmd {
            dev_id: u32::MAX,
            queue_id: u16::MAX,
            len: std::mem::size_of::<UblksrvCtrlDevInfo>() as u16,
            addr: &mut dev_info as *mut UblksrvCtrlDevInfo as u64,
            ..UblksrvCtrlCmd::default()
        };

        if let Err(first_err) =
            send_ctrl_cmd(&mut ctrl_ring, ctrl_file.as_raw_fd(), UBLK_U_CMD_ADD_DEV, &add_cmd)
        {
            // Retry with legacy Linux 6.0-6.4 raw opcodes if `UBLK_F_CMD_IOCTL_ENCODE` returned EINVAL.
            let is_einval = first_err
                .chain()
                .filter_map(|c| c.downcast_ref::<std::io::Error>())
                .any(|e| e.raw_os_error() == Some(libc::EINVAL));
            if !is_einval {
                return Err(first_err);
            }
            use_ioctl_encode = false;
            dev_info.flags = UBLK_F_URING_CMD_COMP_IN_TASK;
            dev_info.dev_id = u32::MAX;
            send_ctrl_cmd(&mut ctrl_ring, ctrl_file.as_raw_fd(), UBLK_CMD_ADD_DEV, &add_cmd)?;
        }

        let dev_id = dev_info.dev_id;
        let set_params_op = if use_ioctl_encode {
            UBLK_U_CMD_SET_PARAMS
        } else {
            UBLK_CMD_SET_PARAMS
        };
        let start_op = if use_ioctl_encode {
            UBLK_U_CMD_START_DEV
        } else {
            UBLK_CMD_START_DEV
        };
        let del_op = if use_ioctl_encode {
            UBLK_U_CMD_DEL_DEV
        } else {
            UBLK_CMD_DEL_DEV
        };
        let fetch_op = if use_ioctl_encode {
            UBLK_U_IO_FETCH_REQ
        } else {
            UBLK_IO_FETCH_REQ
        };
        let commit_op = if use_ioctl_encode {
            UBLK_U_IO_COMMIT_AND_FETCH_REQ
        } else {
            UBLK_IO_COMMIT_AND_FETCH_REQ
        };

        let cleanup_dev = |ring: &mut RawRing, fd: i32| {
            let cmd = UblksrvCtrlCmd {
                dev_id,
                queue_id: u16::MAX,
                ..UblksrvCtrlCmd::default()
            };
            let _ = send_ctrl_cmd(ring, fd, del_op, &cmd);
        };

        let mut params = UblkParams::for_backend(
            backend.total_bytes(),
            backend.read_only(),
            max_io_buf_bytes,
        );
        let set_cmd = UblksrvCtrlCmd {
            dev_id,
            queue_id: u16::MAX,
            len: std::mem::size_of::<UblkParams>() as u16,
            addr: &mut params as *mut UblkParams as u64,
            ..UblksrvCtrlCmd::default()
        };
        if let Err(e) = send_ctrl_cmd(&mut ctrl_ring, ctrl_file.as_raw_fd(), set_params_op, &set_cmd) {
            cleanup_dev(&mut ctrl_ring, ctrl_file.as_raw_fd());
            return Err(e);
        }

        let char_path = format!("/dev/ublkc{dev_id}");
        let char_file = match OpenOptions::new().read(true).write(true).open(&char_path) {
            Ok(f) => f,
            Err(e) => {
                cleanup_dev(&mut ctrl_ring, ctrl_file.as_raw_fd());
                return Err(e).with_context(|| format!("open {char_path}"));
            }
        };

        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_for_io = stop_flag.clone();
        let (ready_tx, ready_rx) = mpsc::channel::<Result<()>>();

        let io_thread = thread::Builder::new()
            .name(format!("layr-ublk-q0-{dev_id}"))
            .spawn(move || {
                let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) }.max(4096) as usize;
                let raw_desc_bytes = (queue_depth as usize) * std::mem::size_of::<UblksrvIoDesc>();
                let desc_map_len = raw_desc_bytes.div_ceil(page_size) * page_size;
                let desc_ptr = unsafe {
                    libc::mmap(
                        ptr::null_mut(),
                        desc_map_len,
                        libc::PROT_READ,
                        libc::MAP_SHARED | libc::MAP_POPULATE,
                        char_file.as_raw_fd(),
                        UBLKSRV_CMD_BUF_OFFSET as libc::off_t,
                    )
                };
                if desc_ptr == libc::MAP_FAILED {
                    let _ = ready_tx.send(
                        Err(std::io::Error::last_os_error()).context("mmap ublkc io descriptors"),
                    );
                    return;
                }

                let mut io_ring = match RawRing::new((queue_depth as u32) * 2, false, false) {
                    Ok(r) => r,
                    Err(e) => {
                        unsafe {
                            libc::munmap(desc_ptr, desc_map_len);
                        }
                        let _ = ready_tx.send(Err(e));
                        return;
                    }
                };

                let mut io_bufs: Vec<Vec<u8>> = (0..queue_depth)
                    .map(|_| vec![0u8; max_io_buf_bytes as usize])
                    .collect();

                for (tag, buf) in io_bufs.iter().enumerate() {
                    let io_cmd = UblksrvIoCmd {
                        q_id: 0,
                        tag: tag as u16,
                        result: 0,
                        addr: buf.as_ptr() as u64,
                    };
                    let cmd_bytes = unsafe {
                        std::slice::from_raw_parts(
                            &io_cmd as *const UblksrvIoCmd as *const u8,
                            std::mem::size_of::<UblksrvIoCmd>(),
                        )
                    };
                    if let Err(e) =
                        io_ring.push_uring_cmd(char_file.as_raw_fd(), fetch_op, tag as u64, cmd_bytes)
                    {
                        unsafe {
                            libc::munmap(desc_ptr, desc_map_len);
                        }
                        let _ = ready_tx.send(Err(e));
                        return;
                    }
                }

                if let Err(e) = io_ring.enter(queue_depth as u32, 0, 0) {
                    unsafe {
                        libc::munmap(desc_ptr, desc_map_len);
                    }
                    let _ = ready_tx.send(Err(e));
                    return;
                }
                let _ = ready_tx.send(Ok(()));

                let descs = desc_ptr as *const UblksrvIoDesc;
                let mut to_submit: u32 = 0;

                loop {
                    if io_ring.enter(to_submit, 1, IORING_ENTER_GETEVENTS).is_err() {
                        break;
                    }
                    to_submit = 0;
                    let mut aborted = false;

                    while let Some(cqe) = io_ring.pop_cqe() {
                        if cqe.res == UBLK_IO_RES_ABORT || cqe.res < 0 || stop_for_io.load(Ordering::Relaxed) {
                            aborted = true;
                            continue;
                        }
                        let tag = cqe.user_data as usize;
                        if tag >= io_bufs.len() {
                            continue;
                        }
                        let desc = unsafe { *descs.add(tag) };
                        let result = handle_ublk_io_request(backend.as_ref(), &desc, &mut io_bufs[tag]);
                        let io_cmd = UblksrvIoCmd {
                            q_id: 0,
                            tag: tag as u16,
                            result,
                            addr: io_bufs[tag].as_ptr() as u64,
                        };
                        let cmd_bytes = unsafe {
                            std::slice::from_raw_parts(
                                &io_cmd as *const UblksrvIoCmd as *const u8,
                                std::mem::size_of::<UblksrvIoCmd>(),
                            )
                        };
                        if io_ring
                            .push_uring_cmd(char_file.as_raw_fd(), commit_op, tag as u64, cmd_bytes)
                            .is_ok()
                        {
                            to_submit += 1;
                        }
                    }

                    if aborted {
                        break;
                    }
                }

                unsafe {
                    libc::munmap(desc_ptr, desc_map_len);
                }
            })?;

        match ready_rx.recv() {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                cleanup_dev(&mut ctrl_ring, ctrl_file.as_raw_fd());
                let _ = io_thread.join();
                return Err(e);
            }
            Err(_) => {
                cleanup_dev(&mut ctrl_ring, ctrl_file.as_raw_fd());
                let _ = io_thread.join();
                bail!("ublk IO worker exited before queue initialization");
            }
        }

        let start_cmd = UblksrvCtrlCmd {
            dev_id,
            queue_id: u16::MAX,
            data: [unsafe { libc::getpid() } as u64],
            ..UblksrvCtrlCmd::default()
        };
        if let Err(e) = send_ctrl_cmd(&mut ctrl_ring, ctrl_file.as_raw_fd(), start_op, &start_cmd) {
            stop_flag.store(true, Ordering::SeqCst);
            cleanup_dev(&mut ctrl_ring, ctrl_file.as_raw_fd());
            let _ = io_thread.join();
            return Err(e);
        }

        let dev_path = PathBuf::from(format!("/dev/ublkb{dev_id}"));
        for _ in 0..50 {
            if dev_path.exists() {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        let _ = fs::write(format!("/sys/block/ublkb{dev_id}/queue/read_ahead_kb"), "1024\n");

        Ok(UblkServer {
            dev_id,
            dev_path,
            inner: Some(LinuxUblkInner {
                ctrl_file,
                ctrl_ring,
                use_ioctl_encode,
                dev_id,
                stop_flag,
                io_thread: Some(io_thread),
            }),
        })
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
}

#[cfg(not(target_os = "linux"))]
impl UblkServer {
    pub fn start(_backend: Arc<dyn BlockBackend>) -> Result<Self> {
        Err(anyhow::Error::new(std::io::Error::from_raw_os_error(libc::ENOSYS))
            .context("kernel ublk block device requires Linux 6.0+ with ublk_drv"))
    }

    pub fn stop(&mut self) {}
}
