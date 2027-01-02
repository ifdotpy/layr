//! OS-level process sandboxing for `layr2 run --sandbox` / `--no-net` (complements LayrFS VFS WritePolicy):
//! - **macOS**: Kernel Seatbelt (`sandbox-exec -p <SBPL>`) restricting writes strictly to the
//!   workspace + declared cache/temp directories, denying reads of host secret directories
//!   (`~/.ssh`, `~/.aws`, `~/.gnupg`, `~/.config/layr-secrets`, `~/.layr/config.toml`, sibling lines),
//!   and optionally denying all network access (`--no-net`).
//! - **Linux**: Native unprivileged **Landlock LSM** (`landlock_create_ruleset` / `landlock_add_rule` /
//!   `landlock_restrict_self`, including ABI v4 TCP deny and ABI v6 abstract `AF_UNIX` scoping
//!   when supported; kernels below ABI v6 skip abstract-socket scoping) plus a minimal **seccomp-BPF**
//!   filter (`--no-net`) applied via `CommandExt::pre_exec` with zero root and zero external crates.

use anyhow::{Result, bail};
use layr_objects::fsutil::user_exec_cmd;
#[cfg(target_os = "macos")]
use layr_objects::fsutil::{LocalTool, local_tool_cmd};
use serde::{Deserialize, Serialize};
#[cfg(unix)]
use std::fs;
use std::{
    path::{Path, PathBuf},
    process::Command,
};

/// Process-level sandbox configuration for `layr2 run --sandbox` / `--no-net`.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct SandboxPolicy {
    /// Enable OS-level filesystem sandboxing (macOS Seatbelt / Linux Landlock).
    pub enabled: bool,
    /// Hide private/encrypted layers from the ephemeral workspace (VFS isolation).
    pub no_private: bool,
    /// Block direct network sockets (macOS Seatbelt `(deny network*)`; Linux Landlock ABI v4 TCP +
    /// ABI v6 abstract `AF_UNIX` socket scoping on kernels >= ABI v6 + seccomp-BPF denying
    /// non-`AF_UNIX` sockets and `io_uring_setup`, while permitting local unnamed and any host
    /// path-bound `AF_UNIX` sockets).
    pub no_network: bool,
    /// Additional writable host paths (e.g. native cache directories linked into the workspace).
    pub extra_rw_paths: Vec<PathBuf>,
    /// Additional read-only host paths allowed inside the sandbox.
    pub extra_ro_paths: Vec<PathBuf>,
    /// Sensitive host paths explicitly denied from reading (in addition to defaults like `~/.ssh`).
    pub deny_read_paths: Vec<PathBuf>,
}

/// Build a `std::process::Command` wrapped with OS sandboxing when `policy.enabled || policy.no_network`.
pub fn build_sandboxed_command(
    program: &str,
    args: &[String],
    workspace_dir: &Path,
    layr_home: &Path,
    policy: &SandboxPolicy,
) -> Result<Command> {
    let mut cmd = if !policy.enabled && !policy.no_network {
        #[expect(clippy::disallowed_methods)]
        let mut c = user_exec_cmd(program);
        c.args(args);
        c
    } else {
        #[cfg(target_os = "macos")]
        {
            build_macos_seatbelt_command(program, args, workspace_dir, layr_home, policy)?
        }
        #[cfg(target_os = "linux")]
        {
            build_linux_sandbox_command(program, args, workspace_dir, layr_home, policy)?
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            let _ = (workspace_dir, layr_home);
            bail!("OS process sandboxing / --no-net is only implemented on macOS (Seatbelt) and Linux (Landlock/seccomp)");
        }
    };
    cmd.env("LAYR_HOME", layr_home).env_remove("LAYR_PROJECT").env_remove("LAYR_LINE");
    Ok(cmd)
}

/// Default host directories containing credentials/secrets that a sandboxed agent must never read.
#[cfg(target_os = "macos")]
fn default_sensitive_paths(layr_home: &Path) -> Vec<PathBuf> {
    let mut out = vec![];
    if let Ok(home) = std::env::var("HOME") {
        let h = PathBuf::from(home);
        for rel in [".ssh", ".aws", ".gnupg", ".config/layr-secrets", ".kube", ".netrc", ".npmrc"] {
            let p = h.join(rel);
            if p.exists() {
                out.push(p);
            }
        }
    }
    // Always protect Layr v2 peer private keys in `<layr_home>/config.toml`!
    let cfg = layr_home.join("config.toml");
    if cfg.exists() {
        out.push(cfg);
    }
    out
}

#[cfg(target_os = "macos")]
fn sbpl_escape(path: &Path) -> String {
    let canon = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    canon.to_string_lossy().replace('\\', "\\\\").replace('"', "\\\"")
}

#[cfg(target_os = "macos")]
fn build_macos_seatbelt_command(
    program: &str,
    args: &[String],
    workspace_dir: &Path,
    layr_home: &Path,
    policy: &SandboxPolicy,
) -> Result<Command> {
    if !Path::new("/usr/bin/sandbox-exec").is_file() {
        bail!("/usr/bin/sandbox-exec not found on macOS host");
    }

    let mut sbpl = String::from("(version 1)\n(allow default)\n");
    if policy.enabled {
        // 1. Deny ALL writes globally, then allow writes strictly inside workspace + extra_rw_paths + dev/tmp
        sbpl.push_str("(deny file-write*)\n");
        sbpl.push_str(&format!("(allow file-write* (subpath \"{}\"))\n", sbpl_escape(workspace_dir)));
        for rw in &policy.extra_rw_paths {
            sbpl.push_str(&format!("(allow file-write* (subpath \"{}\"))\n", sbpl_escape(rw)));
        }
        for dev in ["/dev/null", "/dev/zero", "/dev/tty", "/dev/fd"] {
            sbpl.push_str(&format!("(allow file-write* (literal \"{dev}\"))\n"));
        }

        // 2. Deny reads to sensitive host secret paths + explicitly requested deny_read_paths
        let mut denied = default_sensitive_paths(layr_home);
        denied.extend(policy.deny_read_paths.iter().cloned());
        for p in denied {
            let esc = sbpl_escape(&p);
            sbpl.push_str(&format!("(deny file-read* (subpath \"{esc}\"))\n"));
            sbpl.push_str(&format!("(deny file-read* (literal \"{esc}\"))\n"));
        }
    }

    // 3. Optional network isolation
    if policy.no_network {
        sbpl.push_str("(deny network*)\n");
    }

    let mut cmd = local_tool_cmd(LocalTool::SandboxExec);
    cmd.arg("-p").arg(sbpl).arg("--").arg(program).args(args);
    Ok(cmd)
}

#[cfg(target_os = "linux")]
fn install_no_net_seccomp() -> std::io::Result<()> {
    #[cfg(not(all(target_endian = "little", any(target_arch = "x86_64", target_arch = "aarch64"))))]
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "--no-net seccomp filter is only implemented on x86_64 and aarch64 Linux",
        ));
    }
    #[cfg(all(target_endian = "little", any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        use libc::*;

        const LD_W_ABS: u16 = (BPF_LD | BPF_W | BPF_ABS) as u16;
        const JMP_JEQ_K: u16 = (BPF_JMP | BPF_JEQ | BPF_K) as u16;
        const JMP_JGE_K: u16 = (BPF_JMP | BPF_JGE | BPF_K) as u16;
        const RET_K: u16 = (BPF_RET | BPF_K) as u16;
        const DENY_EACCES: u32 = SECCOMP_RET_ERRNO | (EACCES as u32);
        #[cfg(target_arch = "x86_64")]
        const AUDIT_ARCH: u32 = 0xC000_003E;
        #[cfg(target_arch = "aarch64")]
        const AUDIT_ARCH: u32 = 0xC000_00B7;

        const fn bpf(code: u16, jt: u8, jf: u8, k: u32) -> sock_filter {
            sock_filter { code, jt, jf, k }
        }
        // Async-signal-safe filter: fail closed on foreign/compat ABI, x32 syscalls, io_uring_setup
        // (prevents IORING_OP_SOCKET bypass), and any socket/socketpair domain other than AF_UNIX.
        const FILTER: [sock_filter; 11] = [
            bpf(LD_W_ABS, 0, 0, 4), // seccomp_data.arch
            bpf(JMP_JEQ_K, 0, 8, AUDIT_ARCH),
            bpf(LD_W_ABS, 0, 0, 0),            // seccomp_data.nr
            bpf(JMP_JGE_K, 6, 0, 0x4000_0000), // block x32 ABI
            bpf(JMP_JEQ_K, 5, 0, SYS_io_uring_setup as u32),
            bpf(JMP_JEQ_K, 1, 0, SYS_socket as u32),
            bpf(JMP_JEQ_K, 0, 2, SYS_socketpair as u32),
            bpf(LD_W_ABS, 0, 0, 16), // args[0] low 32 bits (domain)
            bpf(JMP_JEQ_K, 0, 1, AF_UNIX as u32),
            bpf(RET_K, 0, 0, SECCOMP_RET_ALLOW),
            bpf(RET_K, 0, 0, DENY_EACCES),
        ];
        let prog = sock_fprog { len: FILTER.len() as u16, filter: FILTER.as_ptr().cast_mut() };
        // SAFETY: PR_SET_NO_NEW_PRIVS is already set by caller; `prog` points to static valid BPF.
        if unsafe { prctl(PR_SET_SECCOMP, SECCOMP_MODE_FILTER, &prog as *const sock_fprog, 0, 0) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }
}

#[cfg(target_os = "linux")]
fn build_linux_sandbox_command(
    program: &str,
    args: &[String],
    workspace_dir: &Path,
    _layr_home: &Path,
    policy: &SandboxPolicy,
) -> Result<Command> {
    use libc::*;
    use std::ffi::CString;
    use std::io::Error;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::process::CommandExt;

    // Landlock ABI constants (linux/landlock.h): v1 bits 0..=12, v2 REFER (13), v3 TRUNCATE (14),
    // v4 TCP BIND/CONNECT, v6 SCOPE_ABSTRACT_UNIX_SOCKET (bit 0; SCOPE_SIGNAL stays off for job control).
    const LANDLOCK_CREATE_RULESET_VERSION: u32 = 1 << 0;
    const LANDLOCK_RULE_PATH_BENEATH: u32 = 1;
    const ACCESS_EXECUTE: u64 = 1 << 0;
    const ACCESS_WRITE_FILE: u64 = 1 << 1;
    const ACCESS_READ_FILE: u64 = 1 << 2;
    const ACCESS_READ_DIR: u64 = 1 << 3;
    const ABI_V1_FS: u64 = (1 << 13) - 1;
    const ACCESS_REFER: u64 = 1 << 13;
    const ACCESS_TRUNCATE: u64 = 1 << 14;
    const ACCESS_NET_TCP: u64 = (1 << 0) | (1 << 1); // BIND_TCP | CONNECT_TCP
    const SCOPE_ABSTRACT_UNIX_SOCKET: u64 = 1 << 0;

    #[repr(C)]
    struct LandlockRulesetAttr {
        handled_access_fs: u64,
        handled_access_net: u64,
        scoped: u64,
    }
    #[repr(C, packed)]
    struct LandlockPathBeneathAttr {
        allowed_access: u64,
        parent_fd: i32,
    }

    #[cfg(not(all(target_endian = "little", any(target_arch = "x86_64", target_arch = "aarch64"))))]
    if policy.no_network {
        bail!("--no-net is only implemented on x86_64 and aarch64 Linux");
    }

    // Probe kernel Landlock ABI version before spawning!
    let abi = unsafe {
        syscall(SYS_landlock_create_ruleset, std::ptr::null::<LandlockRulesetAttr>(), 0usize, LANDLOCK_CREATE_RULESET_VERSION)
    };
    if policy.enabled && abi < 1 {
        bail!("Linux kernel Landlock LSM unavailable (abi={abi}); cannot enforce --sandbox");
    }

    let handled_fs: u64 = if policy.enabled {
        ABI_V1_FS | if abi >= 2 { ACCESS_REFER } else { 0 } | if abi >= 3 { ACCESS_TRUNCATE } else { 0 }
    } else {
        0
    };
    let handled_net: u64 = if policy.no_network && abi >= 4 { ACCESS_NET_TCP } else { 0 };
    let scoped: u64 = if policy.no_network && abi >= 6 { SCOPE_ABSTRACT_UNIX_SOCKET } else { 0 };
    let attr_size = if abi >= 6 {
        size_of::<LandlockRulesetAttr>()
    } else if abi >= 4 {
        2 * size_of::<u64>()
    } else {
        size_of::<u64>()
    };
    let no_network = policy.no_network;

    let ro_access: u64 = ACCESS_EXECUTE | ACCESS_READ_FILE | ACCESS_READ_DIR;
    let rw_access: u64 = handled_fs;

    // Collect pre-canonicalized CStrings for `pre_exec` (async-signal-safe: zero allocations inside closure!)
    fn canonical_cpaths<'a>(paths: impl IntoIterator<Item = &'a Path>) -> Vec<CString> {
        paths.into_iter().filter_map(|p| CString::new(fs::canonicalize(p).ok()?.as_os_str().as_bytes()).ok()).collect()
    }
    let (rw_cpaths, ro_cpaths, dev_ro_files, dev_rw_files) = if policy.enabled {
        let system_dirs = ["/usr", "/bin", "/sbin", "/lib", "/lib64", "/etc", "/proc"].map(Path::new);
        (
            canonical_cpaths(std::iter::once(workspace_dir).chain(policy.extra_rw_paths.iter().map(PathBuf::as_path))),
            canonical_cpaths(system_dirs.into_iter().chain(policy.extra_ro_paths.iter().map(PathBuf::as_path))),
            canonical_cpaths(["/dev/urandom", "/dev/random", "/dev/zero"].map(Path::new)),
            canonical_cpaths(["/dev/null", "/dev/tty"].map(Path::new)),
        )
    } else {
        (Vec::new(), Vec::new(), Vec::new(), Vec::new())
    };
    let dev_ro_access = ACCESS_READ_FILE & handled_fs;
    let dev_file_access = (ACCESS_READ_FILE | ACCESS_WRITE_FILE | ACCESS_TRUNCATE) & handled_fs;

    #[expect(clippy::disallowed_methods)]
    let mut cmd = user_exec_cmd(program);
    cmd.args(args);

    // SAFETY: only async-signal-safe syscalls (`open`, `close`, `prctl`, `syscall`) are called inside `pre_exec`.
    unsafe {
        cmd.pre_exec(move || {
            if prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
                return Err(Error::last_os_error());
            }
            if handled_fs != 0 || handled_net != 0 {
                let attr = LandlockRulesetAttr { handled_access_fs: handled_fs, handled_access_net: handled_net, scoped };
                let ruleset_fd =
                    syscall(SYS_landlock_create_ruleset, &attr as *const LandlockRulesetAttr, attr_size, 0u32) as i32;
                if ruleset_fd < 0 {
                    return Err(Error::last_os_error());
                }
                if handled_fs != 0 {
                    let add_paths = |paths: &[CString], access: u64, is_dir: bool| {
                        let flags = if is_dir { O_PATH | O_CLOEXEC | O_DIRECTORY } else { O_PATH | O_CLOEXEC };
                        for cpath in paths {
                            let fd = open(cpath.as_ptr(), flags);
                            if fd < 0 {
                                continue;
                            }
                            let rule = LandlockPathBeneathAttr { allowed_access: access, parent_fd: fd };
                            let _ =
                                syscall(SYS_landlock_add_rule, ruleset_fd, LANDLOCK_RULE_PATH_BENEATH, &rule as *const _, 0u32);
                            close(fd);
                        }
                    };
                    add_paths(&rw_cpaths, rw_access, true);
                    add_paths(&ro_cpaths, ro_access, true);
                    add_paths(&dev_ro_files, dev_ro_access, false);
                    add_paths(&dev_rw_files, dev_file_access, false);
                }
                let ok = syscall(SYS_landlock_restrict_self, ruleset_fd, 0u32) == 0;
                let err = Error::last_os_error();
                close(ruleset_fd);
                if !ok {
                    return Err(err);
                }
            }
            if no_network {
                install_no_net_seccomp()?;
            }
            Ok(())
        });
    }

    Ok(cmd)
}
