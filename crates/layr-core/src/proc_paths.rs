//! Paths that running processes hold: current directories, executables and open files.
//!
//! Only processes this user may inspect are visible. Memory-mapped files are seen on
//! Linux, and on macOS only as the executable path.

use std::path::{Path, PathBuf};

/// A path a process holds, with the process id and the kind of use.
#[derive(Clone, Debug)]
pub struct HeldPath {
    pub pid: i32,
    pub kind: &'static str,
    pub path: PathBuf,
}

/// Scan all visible processes once. `None` means this platform has no scan.
pub fn held_paths() -> Option<Vec<HeldPath>> {
    imp::held_paths()
}

/// The first process use under `dir`, if any.
pub fn first_held_under<'a>(held: &'a [HeldPath], dir: &Path) -> Option<&'a HeldPath> {
    let canon = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    held.iter().find(|h| h.path.starts_with(&canon) || h.path.starts_with(dir))
}

#[cfg(target_os = "linux")]
mod imp {
    use super::HeldPath;
    use std::fs;
    use std::path::PathBuf;

    pub fn held_paths() -> Option<Vec<HeldPath>> {
        let mut out = Vec::new();
        let me = std::process::id() as i32;
        for entry in fs::read_dir("/proc").ok()?.flatten() {
            let Some(pid) = entry.file_name().to_str().and_then(|s| s.parse::<i32>().ok()) else { continue };
            if pid == me {
                continue;
            }
            let base = entry.path();
            for (link, kind) in [("cwd", "cwd"), ("exe", "executable")] {
                if let Ok(p) = fs::read_link(base.join(link)) {
                    out.push(HeldPath { pid, kind, path: p });
                }
            }
            if let Ok(fds) = fs::read_dir(base.join("fd")) {
                for fd in fds.flatten() {
                    if let Ok(p) = fs::read_link(fd.path())
                        && p.is_absolute()
                    {
                        out.push(HeldPath { pid, kind: "open file", path: p });
                    }
                }
            }
            if let Ok(maps) = fs::read_to_string(base.join("maps")) {
                for line in maps.lines() {
                    if let Some(i) = line.find(" /") {
                        out.push(HeldPath {
                            pid,
                            kind: "mapped file",
                            path: PathBuf::from(line[i + 1..].trim_end_matches(" (deleted)")),
                        });
                    }
                }
            }
        }
        Some(out)
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use super::HeldPath;
    use std::ffi::{CStr, c_int, c_void};
    use std::mem::{size_of, zeroed};
    use std::os::unix::ffi::OsStrExt;
    use std::path::PathBuf;

    // From <sys/proc_info.h>. The libc crate does not define these two.
    const PROC_PIDFDVNODEPATHINFO: c_int = 2;
    #[repr(C)]
    struct ProcFileInfo {
        fi_openflags: u32,
        fi_status: u32,
        fi_offset: i64,
        fi_type: i32,
        fi_guardflags: u32,
    }
    #[repr(C)]
    struct VnodeFdInfoWithPath {
        pfi: ProcFileInfo,
        pvip: libc::vnode_info_path,
    }

    fn path_of(vip: &libc::vnode_info_path) -> Option<PathBuf> {
        let raw = &vip.vip_path as *const _ as *const libc::c_char;
        // SAFETY: the kernel writes a NUL-terminated string into the MAXPATHLEN buffer.
        let s = unsafe { CStr::from_ptr(raw) };
        let bytes = s.to_bytes();
        (!bytes.is_empty()).then(|| PathBuf::from(std::ffi::OsStr::from_bytes(bytes)))
    }

    pub fn held_paths() -> Option<Vec<HeldPath>> {
        // SAFETY: plain libproc calls with buffers sized from their own answers.
        unsafe {
            let n = libc::proc_listallpids(std::ptr::null_mut(), 0);
            if n <= 0 {
                return None;
            }
            let mut pids = vec![0 as c_int; n as usize * 2 + 64];
            let n = libc::proc_listallpids(pids.as_mut_ptr() as *mut c_void, (pids.len() * size_of::<c_int>()) as c_int);
            if n <= 0 {
                return None;
            }
            pids.truncate(n as usize);
            let me = std::process::id() as c_int;
            let mut out = Vec::new();
            for pid in pids.into_iter().filter(|&p| p > 0 && p != me) {
                let mut vpi: libc::proc_vnodepathinfo = zeroed();
                let sz = size_of::<libc::proc_vnodepathinfo>() as c_int;
                if libc::proc_pidinfo(pid, libc::PROC_PIDVNODEPATHINFO, 0, &mut vpi as *mut _ as *mut c_void, sz) == sz
                    && let Some(p) = path_of(&vpi.pvi_cdir)
                {
                    out.push(HeldPath { pid, kind: "cwd", path: p });
                }
                let mut exe = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
                let len = libc::proc_pidpath(pid, exe.as_mut_ptr() as *mut c_void, exe.len() as u32);
                if len > 0 {
                    exe.truncate(len as usize);
                    out.push(HeldPath { pid, kind: "executable", path: PathBuf::from(std::ffi::OsStr::from_bytes(&exe)) });
                }
                let bytes = libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, std::ptr::null_mut(), 0);
                if bytes <= 0 {
                    continue;
                }
                let cap = bytes as usize / size_of::<libc::proc_fdinfo>() + 32;
                let mut fds: Vec<libc::proc_fdinfo> = vec![zeroed(); cap];
                let bytes = libc::proc_pidinfo(
                    pid,
                    libc::PROC_PIDLISTFDS,
                    0,
                    fds.as_mut_ptr() as *mut c_void,
                    (cap * size_of::<libc::proc_fdinfo>()) as c_int,
                );
                if bytes <= 0 {
                    continue;
                }
                fds.truncate(bytes as usize / size_of::<libc::proc_fdinfo>());
                for fd in fds.iter().filter(|f| f.proc_fdtype == libc::PROX_FDTYPE_VNODE as u32) {
                    let mut info: VnodeFdInfoWithPath = zeroed();
                    let sz = size_of::<VnodeFdInfoWithPath>() as c_int;
                    if libc::proc_pidfdinfo(pid, fd.proc_fd, PROC_PIDFDVNODEPATHINFO, &mut info as *mut _ as *mut c_void, sz)
                        == sz
                        && let Some(p) = path_of(&info.pvip)
                    {
                        out.push(HeldPath { pid, kind: "open file", path: p });
                    }
                }
            }
            Some(out)
        }
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
mod imp {
    pub fn held_paths() -> Option<Vec<super::HeldPath>> {
        None
    }
}
