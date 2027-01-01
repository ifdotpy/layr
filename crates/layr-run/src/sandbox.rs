//! OS-level process sandboxing for `layr2 run --sandbox` (complements LayrFS VFS WritePolicy):
//! - **macOS**: Kernel Seatbelt (`sandbox-exec -p <SBPL>`) restricting writes strictly to the
//!   workspace + declared cache/temp directories, denying reads of host secret directories
//!   (`~/.ssh`, `~/.aws`, `~/.gnupg`, `~/.config/layr-secrets`, `~/.layr/config.toml`, sibling lines),
//!   and optionally denying all network access (`--no-net`).
//! - **Linux**: Native unprivileged **Landlock LSM** (`landlock_create_ruleset` / `landlock_add_rule` /
//!   `landlock_restrict_self`) applied via `CommandExt::pre_exec` with zero root and zero external
//!   dependencies, restricting filesystem access strictly to the workspace, declared caches, `/tmp`,
//!   and read-only system runtime paths.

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

/// Process-level sandbox configuration for `layr2 run --sandbox`.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SandboxPolicy {
    /// Enable OS-level process sandboxing (macOS Seatbelt / Linux Landlock).
    #[serde(default)]
    pub enabled: bool,
    /// Hide private/encrypted layers from the ephemeral workspace (VFS isolation).
    #[serde(default)]
    pub no_private: bool,
    /// Block outbound/inbound network access inside the sandbox (supported on macOS Seatbelt).
    #[serde(default)]
    pub no_network: bool,
    /// Additional writable host paths (e.g. native cache directories linked into the workspace).
    #[serde(default)]
    pub extra_rw_paths: Vec<PathBuf>,
    /// Additional read-only host paths allowed inside the sandbox.
    #[serde(default)]
    pub extra_ro_paths: Vec<PathBuf>,
    /// Sensitive host paths explicitly denied from reading (in addition to defaults like `~/.ssh`).
    #[serde(default)]
    pub deny_read_paths: Vec<PathBuf>,
}

/// Build a `std::process::Command` wrapped with OS sandboxing when `policy.enabled` is true.
pub fn build_sandboxed_command(
    program: &str,
    args: &[String],
    workspace_dir: &Path,
    layr_home: &Path,
    policy: &SandboxPolicy,
) -> Result<Command> {
    let mut cmd = if !policy.enabled {
        if policy.no_network {
            bail!("--no-net requires --sandbox to enforce OS network isolation");
        }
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
            build_linux_landlock_command(program, args, workspace_dir, layr_home, policy)?
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            let _ = (workspace_dir, layr_home);
            bail!("OS process sandboxing is only implemented on macOS (Seatbelt) and Linux (Landlock)");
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

    let mut sbpl = String::new();
    sbpl.push_str("(version 1)\n");
    sbpl.push_str("(allow default)\n");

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

    // 3. Optional network isolation
    if policy.no_network {
        sbpl.push_str("(deny network*)\n");
    }

    let mut cmd = local_tool_cmd(LocalTool::SandboxExec);
    cmd.arg("-p").arg(sbpl).arg("--").arg(program).args(args);
    Ok(cmd)
}

#[cfg(target_os = "linux")]
fn build_linux_landlock_command(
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

    // Landlock ABI constants (linux/landlock.h)
    const LANDLOCK_CREATE_RULESET_VERSION: u32 = 1 << 0;
    const LANDLOCK_RULE_PATH_BENEATH: u32 = 1;

    const ACCESS_EXECUTE: u64 = 1 << 0;
    const ACCESS_WRITE_FILE: u64 = 1 << 1;
    const ACCESS_READ_FILE: u64 = 1 << 2;
    const ACCESS_READ_DIR: u64 = 1 << 3;
    const ACCESS_REMOVE_DIR: u64 = 1 << 4;
    const ACCESS_REMOVE_FILE: u64 = 1 << 5;
    const ACCESS_MAKE_CHAR: u64 = 1 << 6;
    const ACCESS_MAKE_DIR: u64 = 1 << 7;
    const ACCESS_MAKE_REG: u64 = 1 << 8;
    const ACCESS_MAKE_SOCK: u64 = 1 << 9;
    const ACCESS_MAKE_FIFO: u64 = 1 << 10;
    const ACCESS_MAKE_BLOCK: u64 = 1 << 11;
    const ACCESS_MAKE_SYM: u64 = 1 << 12;
    const ACCESS_REFER: u64 = 1 << 13;
    const ACCESS_TRUNCATE: u64 = 1 << 14;
    const ACCESS_NET_BIND_TCP: u64 = 1 << 0;
    const ACCESS_NET_CONNECT_TCP: u64 = 1 << 1;

    #[repr(C)]
    struct LandlockRulesetAttr {
        handled_access_fs: u64,
        handled_access_net: u64,
    }

    #[repr(C, packed)]
    struct LandlockPathBeneathAttr {
        allowed_access: u64,
        parent_fd: i32,
    }

    // Probe kernel Landlock ABI version before spawning!
    let abi = unsafe {
        syscall(SYS_landlock_create_ruleset, std::ptr::null::<LandlockRulesetAttr>(), 0usize, LANDLOCK_CREATE_RULESET_VERSION)
    };
    if abi < 1 {
        bail!("Linux kernel Landlock LSM unavailable (abi={abi}); cannot enforce --sandbox");
    }
    if policy.no_network && abi < 4 {
        bail!("Linux kernel Landlock ABI v4+ is required to enforce --no-net (current abi={abi})");
    }
    let handled_net = if policy.no_network { ACCESS_NET_BIND_TCP | ACCESS_NET_CONNECT_TCP } else { 0 };
    let attr_size = if handled_net != 0 { size_of::<LandlockRulesetAttr>() } else { size_of::<u64>() };

    let mut handled_fs: u64 = ACCESS_EXECUTE
        | ACCESS_WRITE_FILE
        | ACCESS_READ_FILE
        | ACCESS_READ_DIR
        | ACCESS_REMOVE_DIR
        | ACCESS_REMOVE_FILE
        | ACCESS_MAKE_CHAR
        | ACCESS_MAKE_DIR
        | ACCESS_MAKE_REG
        | ACCESS_MAKE_SOCK
        | ACCESS_MAKE_FIFO
        | ACCESS_MAKE_BLOCK
        | ACCESS_MAKE_SYM;
    if abi >= 2 {
        handled_fs |= ACCESS_REFER;
    }
    if abi >= 3 {
        handled_fs |= ACCESS_TRUNCATE;
    }

    let ro_access: u64 = ACCESS_EXECUTE | ACCESS_READ_FILE | ACCESS_READ_DIR;
    let rw_access: u64 = handled_fs;

    // Collect pre-canonicalized CStrings for `pre_exec` (async-signal-safe: zero allocations inside closure!)
    fn canonical_cpaths<'a>(paths: impl IntoIterator<Item = &'a Path>) -> Vec<CString> {
        paths.into_iter().filter_map(|p| CString::new(fs::canonicalize(p).ok()?.as_os_str().as_bytes()).ok()).collect()
    }
    let rw_cpaths = canonical_cpaths(std::iter::once(workspace_dir).chain(policy.extra_rw_paths.iter().map(PathBuf::as_path)));

    // Allow read-only runtime system dirs + any extra_ro_paths (strictly excluding $HOME secrets & sibling lines!)
    let system_dirs = ["/usr", "/bin", "/sbin", "/lib", "/lib64", "/etc", "/proc"].map(Path::new);
    let ro_cpaths = canonical_cpaths(system_dirs.into_iter().chain(policy.extra_ro_paths.iter().map(PathBuf::as_path)));

    let dev_ro_files = canonical_cpaths(["/dev/urandom", "/dev/random", "/dev/zero"].map(Path::new));
    let dev_ro_access = ACCESS_READ_FILE & handled_fs;

    // Also allow read/write on `/dev/null` so shell redirections work cleanly
    let dev_rw_files = canonical_cpaths(["/dev/null", "/dev/tty"].map(Path::new));
    let dev_file_access = (ACCESS_READ_FILE | ACCESS_WRITE_FILE | ACCESS_TRUNCATE) & handled_fs;

    let mut cmd = user_exec_cmd(program);
    cmd.args(args);

    // SAFETY: only async-signal-safe syscalls (`open`, `close`, `prctl`, `syscall`) are called inside `pre_exec`.
    unsafe {
        cmd.pre_exec(move || {
            let attr = LandlockRulesetAttr { handled_access_fs: handled_fs, handled_access_net: handled_net };
            let ruleset_fd = syscall(SYS_landlock_create_ruleset, &attr as *const LandlockRulesetAttr, attr_size, 0u32) as i32;
            if ruleset_fd < 0 {
                return Err(Error::last_os_error());
            }

            let add_paths = |paths: &[CString], access: u64, is_dir: bool| {
                let flags = if is_dir { O_PATH | O_CLOEXEC | O_DIRECTORY } else { O_PATH | O_CLOEXEC };
                for cpath in paths {
                    let fd = open(cpath.as_ptr(), flags);
                    if fd < 0 {
                        continue;
                    }
                    let rule = LandlockPathBeneathAttr { allowed_access: access, parent_fd: fd };
                    let _ = syscall(SYS_landlock_add_rule, ruleset_fd, LANDLOCK_RULE_PATH_BENEATH, &rule as *const _, 0u32);
                    close(fd);
                }
            };

            add_paths(&rw_cpaths, rw_access, true);
            add_paths(&ro_cpaths, ro_access, true);
            add_paths(&dev_ro_files, dev_ro_access, false);
            add_paths(&dev_rw_files, dev_file_access, false);

            let restricted =
                prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) == 0 && syscall(SYS_landlock_restrict_self, ruleset_fd, 0u32) == 0;
            let err = Error::last_os_error();
            close(ruleset_fd);
            if restricted { Ok(()) } else { Err(err) }
        });
    }

    Ok(cmd)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_network_without_sandbox_fails_closed() {
        let policy = SandboxPolicy { enabled: false, no_network: true, ..Default::default() };
        let err = build_sandboxed_command("/bin/echo", &[], Path::new("/tmp"), Path::new("/tmp"), &policy).unwrap_err();
        assert!(err.to_string().contains("--no-net"), "unexpected error: {err:#}");
    }
}
