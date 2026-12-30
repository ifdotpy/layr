use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use anyhow::{Context, Result, bail};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::Backend;

/// Isolated temporary workspace with dedicated `HOME`, `LAYR_HOME`, `LAYR_ROOT`,
/// and `bin/` for shell shims. Scrubs hostile inherited env vars (`LAYR_*`, `GIT_*`,
/// `AWS_*`, `CARGO_TARGET_DIR`, `RUSTFLAGS`) and cleans up on drop unless panicked.
pub struct Sandbox {
    root: PathBuf,
    home: PathBuf,
    layr_root: PathBuf,
    bin_dir: PathBuf,
    backend: Backend,
    keep: bool,
}

impl Sandbox {
    pub fn new(label: &str) -> Result<Self> {
        Self::new_for_backend(label, Backend::Plain)
    }

    /// Create a sandbox placed on the filesystem root belonging to `backend`.
    pub fn new_for_backend(label: &str, backend: Backend) -> Result<Self> {
        assert_safe_test_environment()?;
        if !backend.is_available() {
            bail!("backend '{}' is unavailable on this host", backend.name());
        }
        let base_root = backend.sandbox_base_dir();
        let base = base_root.join(format!(
            "layr-it-{}-{}-{}-{}",
            backend.name(),
            sanitize_label(label),
            std::process::id(),
            uuid::Uuid::now_v7().simple()
        ));
        let home = base.join("home");
        let layr_root = base.join("root");
        let bin_dir = base.join("bin");
        fs::create_dir_all(&home)?;
        fs::create_dir_all(&layr_root)?;
        fs::create_dir_all(&bin_dir)?;
        Ok(Self { root: base, home, layr_root, bin_dir, backend, keep: false })
    }

    pub fn dir(&self) -> &Path {
        &self.root
    }

    pub fn home(&self) -> &Path {
        &self.home
    }

    pub fn layr_root(&self) -> &Path {
        &self.layr_root
    }

    pub fn bin_dir(&self) -> &Path {
        &self.bin_dir
    }

    pub fn backend(&self) -> Backend {
        self.backend
    }

    /// Keep the sandbox directory on disk even if the test succeeds (useful for debugging).
    pub fn keep_on_exit(&mut self) {
        self.keep = true;
    }

    /// Write a tiny executable shell shim into `sandbox.bin_dir()`, prepended to `PATH`.
    #[cfg(unix)]
    pub fn shim_script(&self, name: &str, body: &str) -> Result<PathBuf> {
        use std::os::unix::fs::PermissionsExt;
        if name.is_empty() || name.contains('/') || name.contains('\\') || name == "." || name == ".." {
            bail!("invalid shim tool name: {name:?}");
        }
        let p = self.bin_dir.join(name);
        fs::write(&p, body)?;
        fs::set_permissions(&p, fs::Permissions::from_mode(0o755))?;
        Ok(p)
    }

    /// Write a minimal `--version` tool shim into `sandbox.bin_dir()`.
    #[cfg(unix)]
    pub fn shim_version_tool(&self, name: &str, version_line: &str) -> Result<PathBuf> {
        let escaped = version_line.replace('\'', "'\\''");
        self.shim_script(
            name,
            &format!("#!/bin/sh\n[ \"$1\" = --version ] || exit 1\nprintf '%s\\n' '{escaped}'\n"),
        )
    }

    /// Build a `PATH` with `sandbox.bin_dir()` prepended ahead of inherited `PATH`.
    pub fn path_env(&self) -> OsString {
        let mut paths = vec![self.bin_dir.clone()];
        if let Some(existing) = std::env::var_os("PATH") {
            paths.extend(std::env::split_paths(&existing));
        }
        std::env::join_paths(paths).unwrap_or_else(|_| self.bin_dir.clone().into_os_string())
    }

    fn apply_isolated_env(&self, cmd: &mut Command) {
        scrub_hostile_env(cmd);
        // Preserve host rustup toolchain lookup when isolating HOME so rustup proxies
        // still find the installed toolchain under standalone `cargo-nextest --archive-file`.
        if std::env::var_os("RUSTUP_HOME").is_none()
            && let Some(host_home) = std::env::var_os("HOME")
        {
            let rustup = PathBuf::from(host_home).join(".rustup");
            if rustup.is_dir() {
                cmd.env("RUSTUP_HOME", rustup);
            }
        }
        cmd.env("HOME", &self.home);
        cmd.env("LAYR_HOME", &self.home);
        cmd.env("LAYR_ROOT", &self.layr_root);
        cmd.env("PATH", self.path_env());
        cmd.env("GIT_CONFIG_NOSYSTEM", "1");
        cmd.env("GIT_CONFIG_GLOBAL", "/dev/null");
        cmd.env("TZ", "UTC");
        cmd.env("LC_ALL", "C");
    }

    fn build_cmd<I, S>(
        &self,
        program: impl AsRef<OsStr>,
        cwd: Option<&Path>,
        prefix_args: Vec<OsString>,
        args: I,
        cost_file_dir: Option<PathBuf>,
    ) -> Cmd
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let mut cmd = Command::new(program);
        self.apply_isolated_env(&mut cmd);
        if let Some(dir) = cwd {
            cmd.current_dir(dir);
        }
        let user_args = args.into_iter().map(|a| a.as_ref().to_os_string()).collect();
        Cmd {
            cmd,
            prefix_args,
            user_args,
            stdin_bytes: None,
            label: String::new(),
            cost_file_dir,
        }
    }

    /// Build a command targeting the `layr` binary with isolated `HOME`, `LAYR_HOME`,
    /// `LAYR_ROOT`, `PATH`, and scrubbed `LAYR_*`/`GIT_*`/`AWS_*` env vars.
    pub fn layr<I, S>(&self, bin: impl AsRef<Path>, cwd: Option<&Path>, args: I) -> Cmd
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let prefix = vec![OsString::from("--home"), self.home.clone().into_os_string()];
        self.build_cmd(bin.as_ref().as_os_str(), cwd, prefix, args, Some(self.root.clone()))
    }

    /// Build an arbitrary command inheriting this sandbox's isolated environment.
    pub fn cmd<I, S>(&self, program: impl AsRef<OsStr>, cwd: Option<&Path>, args: I) -> Cmd
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.build_cmd(program, cwd, Vec::new(), args, None)
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        if self.keep || std::thread::panicking() {
            eprintln!("layr-testkit: keeping sandbox on failure at {}", self.root.display());
            return;
        }
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// Remove inherited environment variables that could leak host credentials, git repos,
/// active layr project/line selection, or build flags into isolated test runs.
pub fn scrub_hostile_env(cmd: &mut Command) {
    for (k, _) in std::env::vars_os() {
        let Some(ks) = k.to_str() else { continue };
        if ks.starts_with("LAYR_")
            || ks.starts_with("GIT_")
            || ks.starts_with("AWS_")
            || matches!(ks, "CARGO_TARGET_DIR" | "RUSTFLAGS" | "CARGO_INCREMENTAL")
        {
            cmd.env_remove(&k);
        }
    }
}

pub struct Cmd {
    cmd: Command,
    prefix_args: Vec<OsString>,
    user_args: Vec<OsString>,
    stdin_bytes: Option<Vec<u8>>,
    label: String,
    cost_file_dir: Option<PathBuf>,
}

impl Cmd {
    pub fn label(mut self, label: impl Into<String>) -> Self {
        self.label = label.into();
        self
    }

    pub fn env(mut self, k: impl AsRef<OsStr>, v: impl AsRef<OsStr>) -> Self {
        self.cmd.env(k, v);
        self
    }

    pub fn env_remove(mut self, k: impl AsRef<OsStr>) -> Self {
        self.cmd.env_remove(k);
        self
    }

    pub fn stdin(mut self, bytes: impl Into<Vec<u8>>) -> Self {
        self.stdin_bytes = Some(bytes.into());
        self
    }

    pub fn raw_mut(&mut self) -> &mut Command {
        &mut self.cmd
    }

    pub fn run(mut self) -> Result<Outcome> {
        self.cmd.args(&self.prefix_args);
        self.cmd.args(&self.user_args);
        let output: Output = if let Some(input) = self.stdin_bytes.take() {
            let mut child = self
                .cmd
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .with_context(|| format!("spawn {:?}", self.cmd))?;
            let mut stdin = child.stdin.take().expect("piped stdin");
            // Write stdin on a scoped helper thread while the current thread drains
            // stdout/stderr via `wait_with_output`, preventing pipe-buffer deadlocks.
            std::thread::scope(|scope| -> Result<Output> {
                let writer = scope.spawn(move || {
                    let res = stdin.write_all(&input);
                    drop(stdin);
                    res
                });
                let wait_res = child.wait_with_output();
                let write_res = writer.join().expect("stdin writer thread panicked");
                let out = wait_res?;
                // Ignore BrokenPipe if child intentionally exited early; fail on other I/O errors.
                if let Err(e) = write_res
                    && e.kind() != std::io::ErrorKind::BrokenPipe
                {
                    return Err(e.into());
                }
                Ok(out)
            })?
        } else {
            self.cmd.output().with_context(|| format!("run {:?}", self.cmd))?
        };
        Ok(Outcome {
            label: self.label,
            status_code: output.status.code(),
            success: output.status.success(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }

    pub fn ok(self) -> Result<Outcome> {
        self.run()?.ensure_success()
    }

    pub fn fails(self) -> Result<Outcome> {
        let out = self.run()?;
        if out.success {
            bail!(
                "{} unexpectedly succeeded\nstdout:\n{}\nstderr:\n{}",
                if out.label.is_empty() { "command" } else { &out.label },
                out.stdout,
                out.stderr
            );
        }
        Ok(out)
    }

    /// Run a `layr` command with `--cost-out <tmp>` placed **before** the subcommand
    /// (so `--` and child commands never swallow it), returning `(Outcome, MeasuredCost)`
    /// regardless of exit code. Fails immediately if called on a non-`layr` `Sandbox::cmd()`.
    pub fn measure_any(mut self) -> Result<(Outcome, crate::MeasuredCost)> {
        let Some(dir) = self.cost_file_dir.clone() else {
            bail!("Cmd::measure() can only be called on Sandbox::layr(), not arbitrary Sandbox::cmd()");
        };
        verify_real_layr_binary(Path::new(self.cmd.get_program()), &dir)?;
        let cost_path = dir.join(format!(".cost-{}.json", uuid::Uuid::now_v7().simple()));
        self.prefix_args.push(OsString::from("--cost-out"));
        self.prefix_args.push(cost_path.clone().into_os_string());
        let out_res = self.run();
        let report_res = fs::read_to_string(&cost_path)
            .with_context(|| format!("read cost report {}", cost_path.display()))
            .and_then(|s| serde_json::from_str::<layr_objects::cost::CostReport>(&s).map_err(Into::into));
        let _ = fs::remove_file(&cost_path);
        let (out, report) = (out_res?, report_res?);
        let audit_ok = out.success
            || (report.command == "daemon status" && out.json_value().is_ok_and(|v| v.get("running").is_some()));
        let measured = crate::cost::record_measured(report.counters, &report.command, audit_ok);
        Ok((out, measured))
    }

    /// Like `measure_any`, additionally asserting exit status 0.
    pub fn measure(self) -> Result<(Outcome, crate::MeasuredCost)> {
        let (out, snap) = self.measure_any()?;
        Ok((out.ensure_success()?, snap))
    }

    /// Run the command, assert exit 0, and verify **canonical DTO serialization**:
    /// deserializes `T` and asserts `serde_json::to_value(&T) == raw_value`.
    /// Catches any undocumented/extra fields or non-canonical output emitted by the CLI.
    pub fn json<T: DeserializeOwned + Serialize>(self) -> Result<T> {
        let out = self.ok()?;
        parse_canonical_json(&out.stdout)
    }
}

fn verify_real_layr_binary(prog: &Path, sandbox_root: &Path) -> Result<()> {
    if !prog.is_absolute() {
        bail!("Cmd::measure() requires an absolute path to the compiled `layr` binary, got {}", prog.display());
    }
    let canon = fs::canonicalize(prog)
        .with_context(|| format!("resolve layr binary {}", prog.display()))?;
    let expected_name = if cfg!(windows) { "layr.exe" } else { "layr" };
    if canon.file_name().and_then(|s| s.to_str()) != Some(expected_name) {
        bail!("Cmd::measure() requires the `{expected_name}` binary, got {}", prog.display());
    }
    if let Ok(sb_canon) = fs::canonicalize(sandbox_root) && canon.starts_with(&sb_canon) {
        bail!("Cmd::measure() refuses sandbox-local shim binary {}", canon.display());
    }
    let Some(env_bin) = std::env::var_os("CARGO_BIN_EXE_layr") else {
        bail!("Cmd::measure() requires CARGO_BIN_EXE_layr to verify the compiled `{expected_name}` binary");
    };
    let expected = fs::canonicalize(&env_bin)
        .with_context(|| format!("resolve CARGO_BIN_EXE_layr {:?}", env_bin))?;
    if canon != expected {
        bail!(
            "Cmd::measure() requires the compiled CARGO_BIN_EXE_layr ({}), got {}",
            expected.display(),
            canon.display()
        );
    }
    let mut head = [0u8; 2];
    if let Ok(mut f) = fs::File::open(&canon)
        && std::io::Read::read_exact(&mut f, &mut head).is_ok()
        && &head == b"#!"
    {
        bail!("Cmd::measure() refuses script shim {}", canon.display());
    }
    Ok(())
}

pub struct Outcome {
    pub label: String,
    pub status_code: Option<i32>,
    pub success: bool,
    pub stdout: String,
    pub stderr: String,
}

impl Outcome {
    pub fn ensure_success(self) -> Result<Self> {
        if !self.success {
            bail!(
                "{} failed (exit={:?})\nstdout:\n{}\nstderr:\n{}",
                if self.label.is_empty() { "command" } else { &self.label },
                self.status_code,
                self.stdout,
                self.stderr
            );
        }
        Ok(self)
    }

    pub fn json_value(&self) -> Result<Value> {
        serde_json::from_str(&self.stdout).with_context(|| format!("parse JSON:\n{}", self.stdout))
    }

    pub fn json_canonical<T: DeserializeOwned + Serialize>(&self) -> Result<T> {
        parse_canonical_json(&self.stdout)
    }
}

/// Deserialize `raw` into `T` and assert canonical roundtrip (`to_value(&T) == raw_value`).
///
/// Note: this intentionally enforces canonical output produced by `layr --json`
/// (exact match against `T`'s `Serialize` representation, including `skip_serializing_if`
/// and `#[serde(default)]` fields).
pub fn parse_canonical_json<T: DeserializeOwned + Serialize>(raw: &str) -> Result<T> {
    let raw_val: Value =
        serde_json::from_str(raw).with_context(|| format!("invalid JSON payload:\n{raw}"))?;
    let typed: T = serde_json::from_value(raw_val.clone()).with_context(|| {
        format!("JSON does not match DTO {}:\n{raw}", std::any::type_name::<T>())
    })?;
    let roundtrip = serde_json::to_value(&typed)?;
    if roundtrip != raw_val {
        bail!(
            "canonical JSON DTO mismatch for {} (extra, omitted, or non-canonical fields)\nraw:       {raw_val}\nroundtrip: {roundtrip}",
            std::any::type_name::<T>()
        );
    }
    Ok(typed)
}

fn sanitize_label(label: &str) -> String {
    label
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .take(40)
        .collect()
}

/// Enforce AGENTS.md: never run layr tests as root, and never with `$TMPDIR` or `$HOME`
/// on a VM-shared host mount (e.g. OrbStack / virtiofs / 9p / osxfs).
pub fn assert_safe_test_environment() -> Result<()> {
    #[cfg(unix)]
    {
        // SAFETY: `geteuid` has no preconditions and cannot fail.
        if unsafe { libc::geteuid() } == 0 {
            bail!("refusing to run layr tests as root (AGENTS.md)");
        }
    }
    #[cfg(target_os = "linux")]
    if let Ok(mounts) = fs::read_to_string("/proc/mounts") {
        let mut check_paths: Vec<(&str, PathBuf)> = vec![("TMPDIR", std::env::temp_dir())];
        if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
            check_paths.push(("HOME", PathBuf::from(home)));
        }
        for (label, raw_path) in check_paths {
            let resolved = fs::canonicalize(&raw_path).unwrap_or(raw_path);
            let path_str = resolved.to_string_lossy();
            for line in mounts.lines() {
                let parts: Vec<&str> = line.split_whitespace().collect();
                if parts.len() >= 3 {
                    let mountpoint = parts[1];
                    let fstype = parts[2];
                    if matches!(fstype, "virtiofs" | "9p" | "fuse.osxfs")
                        && (path_str == mountpoint
                            || path_str.starts_with(&format!("{mountpoint}/")))
                    {
                        bail!(
                            "refusing to run layr tests with {label} ({}) on shared VM mount {} ({fstype})",
                            resolved.display(),
                            mountpoint
                        );
                    }
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;

    #[derive(Debug, Serialize, Deserialize, PartialEq)]
    struct SampleDto {
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
    }

    #[test]
    fn canonical_json_accepts_exact_match_and_rejects_extra_or_noncanonical() {
        let exact: SampleDto = parse_canonical_json(r#"{"name":"ok"}"#).unwrap();
        assert_eq!(exact, SampleDto { name: "ok".into(), note: None });

        let extra = parse_canonical_json::<SampleDto>(r#"{"name":"ok","extra":true}"#).unwrap_err();
        assert!(extra.to_string().contains("canonical JSON DTO mismatch"), "{extra}");

        // Explicit null for a `skip_serializing_if = "Option::is_none"` field is non-canonical.
        let non_canon =
            parse_canonical_json::<SampleDto>(r#"{"name":"ok","note":null}"#).unwrap_err();
        assert!(non_canon.to_string().contains("canonical JSON DTO mismatch"), "{non_canon}");
    }

    #[test]
    fn sandbox_creates_isolated_dirs_and_cleans_up() {
        let path = {
            let sb = Sandbox::new("unit-clean").unwrap();
            assert!(sb.home().is_dir());
            assert!(sb.layr_root().is_dir());
            assert!(sb.bin_dir().is_dir());
            sb.dir().to_path_buf()
        };
        assert!(!path.exists(), "sandbox should clean up on normal drop");
    }

    #[cfg(unix)]
    #[test]
    fn sandbox_shim_and_large_piped_stdin_do_not_deadlock() {
        let sb = Sandbox::new("unit-pipe").unwrap();
        sb.shim_version_tool("layr-test-dummy-tool", "dummy 9.9.9").unwrap();
        let out = sb.cmd("layr-test-dummy-tool", None, ["--version"]).ok().unwrap();
        assert_eq!(out.stdout.trim(), "dummy 9.9.9");

        // 256 KiB exceeds the 64 KiB Linux pipe buffer; must complete without deadlock.
        let payload = vec![b'x'; 256 * 1024];
        let echoed = sb.cmd("cat", None, std::iter::empty::<&str>()).stdin(payload.clone()).ok().unwrap();
        assert_eq!(echoed.stdout.len(), payload.len());
    }
}
