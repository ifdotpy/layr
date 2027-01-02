//! Pure-Rust Linux NBD (Network Block Device) server & kernel `/dev/nbdN` attachment.
//!
//! Uses standard Linux UAPI ioctls (`include/uapi/linux/nbd.h`) over a local `AF_UNIX`
//! `socketpair` — zero external dependencies, works out-of-the-box with `nbd.ko` on EKS AL2023
//! Linux 6.x, and pipelines out-of-order `READ` replies across a worker pool using NBD's 64-bit
//! request handle.

use crate::block_store::BlockBackend;
#[cfg(unix)]
use anyhow::{Context, anyhow};
use anyhow::{Result, bail};
#[cfg(unix)]
use std::{
    io::{ErrorKind::UnexpectedEof, Read, Write},
    mem::DropGuard,
    net::Shutdown,
    os::unix::net::UnixStream,
    sync::mpsc,
    thread,
    time::Duration,
};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};
#[cfg(target_os = "linux")]
use std::{sync::Mutex, thread::JoinHandle};

pub const NBD_REQUEST_MAGIC: u32 = 0x2560_9513;
pub const NBD_REPLY_MAGIC: u32 = 0x6744_6698;

pub const NBD_CMD_READ: u16 = 0;
pub const NBD_CMD_WRITE: u16 = 1;
pub const NBD_CMD_DISC: u16 = 2;
pub const NBD_CMD_FLUSH: u16 = 3;
pub const NBD_CMD_TRIM: u16 = 4;

pub const NBD_FLAG_HAS_FLAGS: u64 = 1 << 0;
pub const NBD_FLAG_READ_ONLY: u64 = 1 << 1;
pub const NBD_FLAG_SEND_FLUSH: u64 = 1 << 2;

/// Serve the Linux kernel NBD wire protocol over `stream` against `backend` until `NBD_CMD_DISC`
/// or EOF. Works on both Linux and macOS (unit tests).
#[cfg(unix)]
pub fn serve_nbd_stream(stream: UnixStream, backend: Arc<dyn BlockBackend>) -> Result<()> {
    let mut reader = stream.try_clone()?;
    let (reply_tx, reply_rx) = mpsc::channel::<Option<(u64, u32, Vec<u8>)>>();
    let (done_tx, done_rx) = mpsc::sync_channel::<()>(1);
    let writer_thread = thread::Builder::new().name("layr-nbd-tx".into()).spawn(move || {
        let mut w = stream;
        for msg in reply_rx {
            let Some((handle, err_code, data)) = msg else { break };
            if w.write_all(&reply_header(handle, err_code)).is_err()
                || (err_code == 0 && !data.is_empty() && w.write_all(&data).is_err())
            {
                break;
            }
        }
        let _ = done_tx.send(());
    })?;
    let mut hdr = [0u8; 28];

    let mut loop_res = Ok(());
    loop {
        match reader.read_exact(&mut hdr) {
            Ok(()) => {}
            Err(e) if e.kind() == UnexpectedEof => break,
            Err(e) => {
                loop_res = Err(e).context("read NBD request header");
                break;
            }
        }

        let magic = u32::from_be_bytes(hdr[0..4].try_into()?);
        if magic != NBD_REQUEST_MAGIC {
            loop_res = Err(anyhow!("invalid NBD request magic: {magic:#x}"));
            break;
        }
        let cmd_type = u16::from_be_bytes(hdr[6..8].try_into()?);
        let handle = u64::from_be_bytes(hdr[8..16].try_into()?);
        let offset = u64::from_be_bytes(hdr[16..24].try_into()?);
        let length = u32::from_be_bytes(hdr[24..28].try_into()?) as usize;

        let err_code = match cmd_type {
            NBD_CMD_DISC => break,
            NBD_CMD_READ => {
                // DropGuard guarantees an EIO reply if an async read task panics or cancels.
                let mut guard = DropGuard::new((reply_tx.clone(), libc::EIO as u32, vec![]), move |(tx, err, data)| {
                    let _ = tx.send(Some((handle, err, data)));
                });
                backend.clone().dispatch_read(
                    offset,
                    vec![0u8; length],
                    length,
                    Box::new(move |res, data| {
                        guard.1 = nbd_errno(res);
                        guard.2 = data;
                    }),
                );
                continue;
            }
            NBD_CMD_WRITE => {
                let mut payload = vec![0u8; length];
                if let Err(e) = reader.read_exact(&mut payload) {
                    loop_res = Err(e).context("read NBD write payload");
                    break;
                }
                if backend.read_only() { libc::EROFS as u32 } else { nbd_errno(backend.write_at(offset, &payload)) }
            }
            NBD_CMD_FLUSH => nbd_errno(backend.flush()),
            NBD_CMD_TRIM => 0,
            _ => libc::EINVAL as u32,
        };
        if reply_tx.send(Some((handle, err_code, vec![]))).is_err() {
            break;
        }
    }
    // Signal stop so parked remote reads never stall teardown; if the client stopped draining
    // replies and blocked `write_all`, shut down the socket after a brief grace window.
    let _ = reply_tx.send(None);
    drop(reply_tx);
    if done_rx.recv_timeout(Duration::from_millis(200)).is_err() {
        let _ = reader.shutdown(Shutdown::Both);
    }
    let _ = writer_thread.join();
    loop_res
}

#[cfg(unix)]
fn nbd_errno(res: Result<()>) -> u32 {
    if res.is_ok() { 0 } else { libc::EIO as u32 }
}

#[cfg(unix)]
fn reply_header(handle: u64, error: u32) -> [u8; 16] {
    let mut reply = [0u8; 16];
    reply[0..4].copy_from_slice(&NBD_REPLY_MAGIC.to_be_bytes());
    reply[4..8].copy_from_slice(&error.to_be_bytes());
    reply[8..16].copy_from_slice(&handle.to_be_bytes());
    reply
}

/// Active kernel `/dev/nbdN` attachment; detaches cleanly on `detach()` or `Drop`.
pub struct AttachedNbd {
    pub dev_path: PathBuf,
    #[cfg(target_os = "linux")]
    nbd_fd: std::fs::File,
    #[cfg(target_os = "linux")]
    do_it_thread: Option<JoinHandle<()>>,
    #[cfg(target_os = "linux")]
    server_thread: Option<JoinHandle<()>>,
}

/// Type alias matching [`crate::ublk::UblkServer`] naming for callers selecting block backends.
pub type NbdServer = AttachedNbd;

impl AttachedNbd {
    pub fn start(backend: Arc<dyn BlockBackend>) -> Result<Self> {
        attach_nbd(backend)
    }

    pub fn dev_path(&self) -> &Path {
        &self.dev_path
    }
}

#[cfg(target_os = "linux")]
mod linux_nbd {
    use super::*;
    use layr_objects::fsutil::{LocalTool, local_tool_cmd};
    use std::{
        fs::{self, OpenOptions},
        os::unix::io::AsRawFd,
    };

    use libc::c_ulong;
    const NBD_SET_SOCK: c_ulong = 0xab00;
    const NBD_SET_BLKSIZE: c_ulong = 0xab01;
    const NBD_DO_IT: c_ulong = 0xab03;
    const NBD_CLEAR_SOCK: c_ulong = 0xab04;
    const NBD_CLEAR_QUE: c_ulong = 0xab05;
    const NBD_SET_SIZE_BLOCKS: c_ulong = 0xab07;
    const NBD_DISCONNECT: c_ulong = 0xab08;
    const NBD_SET_TIMEOUT: c_ulong = 0xab09;
    const NBD_SET_FLAGS: c_ulong = 0xab0a;

    static ALLOC_LOCK: Mutex<()> = Mutex::new(());

    fn nbd_ioctl(fd: i32, request: c_ulong, arg: u64, name: &str) -> Result<()> {
        if unsafe { libc::ioctl(fd, request as _, arg as c_ulong) } < 0 {
            bail!("{name} failed: {}", std::io::Error::last_os_error());
        }
        Ok(())
    }

    pub fn ensure_nbd_module() -> Result<()> {
        if !Path::new("/dev/nbd0").exists() {
            let status = local_tool_cmd(LocalTool::Modprobe)
                .args(["nbd", "max_part=0", "nbds_max=64"])
                .status()
                .context("exec modprobe nbd")?;
            if !status.success() {
                bail!("modprobe nbd failed with {status}");
            }
        }
        Ok(())
    }

    pub fn attach_nbd(backend: Arc<dyn BlockBackend>) -> Result<AttachedNbd> {
        ensure_nbd_module()?;
        let _guard = ALLOC_LOCK.lock().unwrap();

        let total_bytes = backend.total_bytes();
        let blksize: u64 = 4096;
        let blocks = total_bytes.div_ceil(blksize).max(1);

        let mut chosen = None;
        for idx in 0..64 {
            let sys_size = format!("/sys/block/nbd{idx}/size");
            let dev_path = PathBuf::from(format!("/dev/nbd{idx}"));
            if !dev_path.exists() {
                continue;
            }
            let sz_str = fs::read_to_string(&sys_size).unwrap_or_default();
            if sz_str.trim() != "0" {
                continue;
            }
            if let Ok(f) = OpenOptions::new().read(true).write(true).open(&dev_path) {
                chosen = Some((dev_path, f));
                break;
            }
        }
        let (dev_path, nbd_fd) = chosen.context("no free /dev/nbd0..63 devices available")?;

        let (kernel_sock, user_sock) = UnixStream::pair().context("create NBD socketpair")?;
        let raw_nbd = nbd_fd.as_raw_fd();
        let raw_sock = kernel_sock.as_raw_fd();

        let access_flag = if backend.read_only() { NBD_FLAG_READ_ONLY } else { NBD_FLAG_SEND_FLUSH };
        for (req, arg, name, required) in [
            (NBD_CLEAR_QUE, 0, "NBD_CLEAR_QUE", false),
            (NBD_CLEAR_SOCK, 0, "NBD_CLEAR_SOCK", false),
            (NBD_SET_BLKSIZE, blksize, "NBD_SET_BLKSIZE", true),
            (NBD_SET_SIZE_BLOCKS, blocks, "NBD_SET_SIZE_BLOCKS", true),
            (NBD_SET_FLAGS, NBD_FLAG_HAS_FLAGS | access_flag, "NBD_SET_FLAGS", false),
            (NBD_SET_TIMEOUT, 120, "NBD_SET_TIMEOUT", false),
            (NBD_SET_SOCK, raw_sock as u64, "NBD_SET_SOCK", true),
        ] {
            let res = nbd_ioctl(raw_nbd, req, arg, name);
            if required {
                res?;
            }
        }

        let server_thread = thread::Builder::new().name(format!("layr-nbd-srv-{}", dev_path.display())).spawn(move || {
            let _ = serve_nbd_stream(user_sock, backend);
        })?;

        let do_it_fd = nbd_fd.try_clone()?;
        let do_it_thread = thread::Builder::new().name(format!("layr-nbd-io-{}", dev_path.display())).spawn(move || {
            let _keep_sock = kernel_sock;
            for (req, name) in [(NBD_DO_IT, "NBD_DO_IT"), (NBD_CLEAR_QUE, "NBD_CLEAR_QUE"), (NBD_CLEAR_SOCK, "NBD_CLEAR_SOCK")] {
                let _ = nbd_ioctl(do_it_fd.as_raw_fd(), req, 0, name);
            }
        })?;

        // Wait briefly until kernel exposes non-zero block size in sysfs (~1-5 ms).
        let dev_name = dev_path.file_name().and_then(|s| s.to_str()).unwrap_or("nbd0");
        let sys_size = format!("/sys/block/{dev_name}/size");
        for _ in 0..50 {
            if let Ok(s) = fs::read_to_string(&sys_size)
                && s.trim() != "0"
                && !s.trim().is_empty()
            {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }

        // Tune Linux NBD queue for high-throughput lazy paging (1 MiB kernel read-ahead +
        // 256 in-flight request slots so sequential `.rlib`/`.rmeta` reads issue large coalesced
        // requests instead of small 4–32 KiB faults).
        let _ = fs::write(format!("/sys/block/{dev_name}/queue/read_ahead_kb"), "1024\n");
        let _ = fs::write(format!("/sys/block/{dev_name}/queue/nr_requests"), "256\n");

        Ok(AttachedNbd { dev_path, nbd_fd, do_it_thread: Some(do_it_thread), server_thread: Some(server_thread) })
    }

    impl AttachedNbd {
        pub fn detach(&mut self) {
            let _ = nbd_ioctl(self.nbd_fd.as_raw_fd(), NBD_DISCONNECT, 0, "NBD_DISCONNECT");
            for t in [self.do_it_thread.take(), self.server_thread.take()].into_iter().flatten() {
                let _ = t.join();
            }
        }
    }

    impl Drop for AttachedNbd {
        fn drop(&mut self) {
            self.detach();
        }
    }
}

#[cfg(target_os = "linux")]
pub use linux_nbd::{attach_nbd, ensure_nbd_module};

#[cfg(not(target_os = "linux"))]
pub fn ensure_nbd_module() -> Result<()> {
    bail!("kernel NBD attachment requires Linux")
}

#[cfg(not(target_os = "linux"))]
pub fn attach_nbd(_backend: Arc<dyn BlockBackend>) -> Result<AttachedNbd> {
    bail!("kernel NBD attachment requires Linux")
}

#[cfg(not(target_os = "linux"))]
impl AttachedNbd {
    pub fn detach(&mut self) {}
}
