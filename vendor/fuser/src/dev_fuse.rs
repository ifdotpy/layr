use std::fs::File;
use std::io;
use std::os::fd::AsFd;
use std::os::fd::AsRawFd;
use std::os::fd::BorrowedFd;

/// The kernel connection of a mount: the `/dev/fuse` device.
#[derive(Debug)]
pub(crate) struct DevFuse {
    file: File,
}

impl AsRawFd for DevFuse {
    fn as_raw_fd(&self) -> std::os::unix::io::RawFd {
        self.file.as_raw_fd()
    }
}

impl AsFd for DevFuse {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.file.as_fd()
    }
}

impl DevFuse {
    /// Called once no event loop of the session is left to read requests.
    pub(crate) fn readers_gone(&self) {}

    pub(crate) fn new(file: File) -> Self {
        Self { file }
    }

    #[cfg(fuser_mount_impl = "pure-rust")]
    pub(crate) const PATH: &'static str = "/dev/fuse";

    #[cfg(fuser_mount_impl = "pure-rust")]
    pub(crate) fn open() -> io::Result<Self> {
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(Self::PATH)
            .map(Self::new)
            .map_err(open_error)
    }
}

/// How the device is provided, and so what to try when it is missing, differs per target
#[cfg(target_os = "linux")]
const MISSING_HINT: &str = ", try 'modprobe fuse'";
#[cfg(target_os = "freebsd")]
const MISSING_HINT: &str = ", try 'kldload fusefs'";
#[cfg(all(
    fuser_mount_impl = "pure-rust",
    not(any(target_os = "linux", target_os = "freebsd"))
))]
const MISSING_HINT: &str = "";

/// Name the device, so that "No such file or directory" says which file
#[cfg(fuser_mount_impl = "pure-rust")]
fn open_error(err: io::Error) -> io::Error {
    let message = if err.kind() == io::ErrorKind::NotFound {
        format!("{} not found{MISSING_HINT}", DevFuse::PATH)
    } else {
        format!("opening {}: {err}", DevFuse::PATH)
    };
    crate::mnt::with_message(err, message)
}
