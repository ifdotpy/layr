//! The `[remote "<name>"]` sections of a line's `.git/config`.
//!
//! Layr writes the project's git remotes into each line's `.git/config`, so `git remote -v` in a
//! line folder shows them and tools that group folders by the `origin` URL see one project on
//! every machine. Each remote gets a `pushurl` that always fails: a plain `git push` from a line
//! folder must not send the line's commits past `layr push` and its layer checks.

use anyhow::{Result, bail};
use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::Path;

/// The project setting that names the URL of `origin` in the `.git/config` of every line.
pub const GIT_ORIGIN_KEY: &str = "git.origin";

/// The `pushurl` of each remote that Layr writes. Git has no `git-remote-layr-push-disabled`
/// helper, so `git push` stops with "remote helper 'layr-push-disabled' aborted session".
pub const PUSH_DISABLED_URL: &str = "layr-push-disabled://use-layr-push";

/// Whether `url` can stand in `.git/config` as it is: no character that git config quotes, and no
/// password. The authority is what follows `scheme:` and its slashes (libcurl reads
/// `https:///user:pw@host` too).
pub fn origin_url_ok(url: &str) -> bool {
    let plain = !url.is_empty() && !url.chars().any(|c| c.is_control() || matches!(c, '"' | '\\' | ';' | '#' | ' '));
    let authority = url
        .split_once(':')
        .filter(|(scheme, _)| !scheme.is_empty() && scheme.bytes().all(|b| b.is_ascii_alphanumeric() || b"+-.".contains(&b)))
        .map(|(_, rest)| rest.trim_start_matches('/').split('/').next().unwrap_or(""))
        .unwrap_or("");
    let password = authority.rsplit_once('@').is_some_and(|(user, _)| user.contains(':'));
    plain && !password
}

/// Whether `url` uses Git remote-helper syntax (`<helper>::<address>`), distinct from IPv6 `[::1]` and absolute paths.
pub fn is_git_remote_helper(url: &str) -> bool {
    url.split_once("::").is_some_and(|(h, _)| !h.contains(['/', '[']))
}

/// Whether `url` is an SCP-style SSH remote (`user@host:path`, `user@[ipv6]:path`, or with
/// `allow_alias` a host alias like `gh-work:org/repo`).
pub fn is_scp_ssh_url(url: &str, allow_alias: bool) -> bool {
    let (has_user, rest) = match url.split_once('@') {
        Some((u, r)) if !u.is_empty() && !u.starts_with('-') && !u.contains(['/', ':']) => (true, r),
        Some(_) => return false,
        None if allow_alias => (false, url),
        None => return false,
    };
    let Some((host, path)) = (if let Some(s) = rest.strip_prefix('[') { s.split_once("]:") } else { rest.split_once(':') })
    else {
        return false;
    };
    !host.is_empty()
        && !host.starts_with('-')
        && !host.contains(['/', '[', ']'])
        && !path.is_empty()
        && !path.starts_with(':')
        && !path.starts_with("//")
        && (has_user || path.contains('/') || path.ends_with(".git"))
}

fn is_git_tcp_url(url: &str) -> bool {
    url.strip_prefix("git://").is_some_and(|r| !r.is_empty() && !r.starts_with(['/', ':']))
}

/// Whether `url` can be the setting `git.origin`: `origin_url_ok`, and a network URL (https, ssh,
/// git, or the `user@host:path` form of ssh). It applies to every line folder of the project, so
/// no local path and no remote helper.
pub fn origin_setting_ok(url: &str) -> bool {
    let network = url.starts_with("https://") || url.starts_with("ssh://") || is_git_tcp_url(url) || is_scp_ssh_url(url, false);
    network && origin_url_ok(url)
}

/// Whether a remote name can stand in `[remote "<name>"]` without quoting.
pub fn remote_name_ok(name: &str) -> bool {
    !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
}

/// Whether an `http(s)://` remote URL names a Git server (and not a Layr peer or cloud).
pub fn is_git_http_url(url: &str) -> bool {
    let rest = url.strip_prefix("https://").or_else(|| url.strip_prefix("http://")).unwrap_or(url);
    let host = rest.split('/').next().unwrap_or("").rsplit('@').next().unwrap_or("").to_ascii_lowercase();
    rest.split('?').next().unwrap_or(rest).ends_with(".git")
        || matches!(host.as_str(), "github.com" | "www.github.com" | "gitlab.com" | "bitbucket.org" | "codeberg.org")
}

/// Whether a Layr remote URL is a Git remote, by the same rules as `RemoteTransport::parse` in
/// `layr-net`, except that a relative path that exists on disk does not count (the answer must not
/// depend on the current folder).
pub fn is_git_remote_url(raw: &str) -> bool {
    let url = raw.trim();
    if is_git_remote_helper(url)
        || ["peer://", "layr+http://", "layr://", "s3+file://", "s3://"].iter().any(|p| url.starts_with(p))
    {
        return false;
    }
    if url.starts_with("ssh://") || url.starts_with("file://") || is_git_tcp_url(url) || is_scp_ssh_url(url, true) {
        return true;
    }
    if url.starts_with("http://") || url.starts_with("https://") {
        return is_git_http_url(url);
    }
    if url.contains("://") {
        return false;
    }
    url.starts_with('/')
        || url.starts_with("./")
        || url.starts_with("../")
        || (!url.starts_with('-') && url.ends_with(".git") && url.split_once(':').is_none_or(|(pre, _)| pre.contains('/')))
}

/// The `[remote]` sections for `remotes` (name -> URL). A name or URL that git config would need to
/// quote, and a URL with a password, is left out.
pub fn render_remote_config(remotes: &BTreeMap<String, String>) -> String {
    let mut text = String::new();
    for (name, url) in remotes {
        if remote_name_ok(name) && origin_url_ok(url) {
            text.push_str(&format!(
                "[remote \"{name}\"]\n\turl = {url}\n\tfetch = +refs/heads/*:refs/remotes/{name}/*\n\tpushurl = {PUSH_DISABLED_URL}\n"
            ));
        }
    }
    text
}

/// Whether a config line starts a section, and if so whether it is a `remote` section
/// (`[remote "x"]` or the old `[remote.x]`; the section name is case-insensitive).
fn section_kind(line: &str) -> Option<bool> {
    let rest = line.trim_start().strip_prefix('[')?;
    let end = rest.find(|c: char| c == ']' || c == '"' || c == '.' || c.is_whitespace()).unwrap_or(rest.len());
    Some(rest[..end].eq_ignore_ascii_case("remote"))
}

/// The config text `text` without its `remote` sections. Every other section stays as it is.
pub fn without_remotes(text: &str) -> String {
    let (mut out, mut in_remote) = (String::new(), false);
    for line in text.split_inclusive('\n') {
        if let Some(remote) = section_kind(line) {
            in_remote = remote;
        }
        if !in_remote {
            out.push_str(line);
        }
    }
    out
}

/// `text` with its `remote` sections replaced by those for `remotes`.
pub fn with_remotes(text: &str, remotes: &BTreeMap<String, String>) -> String {
    let mut out = without_remotes(text);
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(&render_remote_config(remotes));
    out
}

fn read_non_symlink(path: &Path, label: &str) -> Result<Option<Vec<u8>>> {
    match fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_symlink() => bail!("refusing to write through symlinked {label} '{}'", path.display()),
        Ok(_) => Ok(Some(fs::read(path)?)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn write_atomic_replacing(
    tmp: &Path,
    path: &Path,
    data: &[u8],
    copy_mode: bool,
    sync: bool,
    busy_msg: Option<&str>,
) -> Result<()> {
    let mut f = match fs::OpenOptions::new().write(true).create_new(true).open(tmp) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && busy_msg.is_some() => bail!("{}", busy_msg.unwrap()),
        Err(e) => return Err(e.into()),
    };
    let written = (|| -> Result<()> {
        #[cfg(unix)]
        if copy_mode {
            use std::os::unix::fs::PermissionsExt;
            f.set_permissions(fs::Permissions::from_mode(fs::metadata(path)?.permissions().mode() & 0o777))?;
        }
        f.write_all(data)?;
        if sync {
            f.sync_all()?;
        }
        fs::rename(tmp, path)?;
        Ok(())
    })();
    if written.is_err() {
        let _ = fs::remove_file(tmp);
    }
    written
}

/// Replace the `remote` sections of `<dot_git_dir>/config` with those for `remotes`. Other sections
/// stay. The write takes git's own `config.lock`, so it never races a `git config` write. Returns
/// whether the file changed; a missing `config` is left missing.
pub fn sync_git_config_remotes(dot_git_dir: &Path, remotes: &BTreeMap<String, String>) -> Result<bool> {
    let path = dot_git_dir.join("config");
    let Some(raw) = read_non_symlink(&path, "Git config")? else {
        return Ok(false);
    };
    let cur = String::from_utf8(raw).map_err(|e| anyhow::anyhow!("non-UTF-8 Git config '{}': {e}", path.display()))?;
    let want = with_remotes(&cur, remotes);
    if want == cur {
        return Ok(false);
    }
    let lock = dot_git_dir.join("config.lock");
    let busy = format!("'{}' exists: another git process writes the config", lock.display());
    write_atomic_replacing(&lock, &path, want.as_bytes(), true, true, Some(&busy)).map(|()| true)
}

const EXCLUDE_START: &str = "# layr-managed-caches-start";
const EXCLUDE_END: &str = "# layr-managed-caches-end";

const INHERITED_START: &str = "# layr-inherited-excludes-start";
const INHERITED_END: &str = "# layr-inherited-excludes-end";

fn git_default_xdg_config_dir() -> Option<std::path::PathBuf> {
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME").filter(|s| !s.is_empty()) {
        return Some(std::path::PathBuf::from(xdg));
    }
    let home = std::env::var_os("HOME").filter(|s| !s.is_empty());
    #[cfg(windows)]
    let home = home.or_else(|| std::env::var_os("USERPROFILE").filter(|s| !s.is_empty()));
    home.map(|h| std::path::PathBuf::from(h).join(".config"))
}

/// Default global Git config paths (ignoring `GIT_CONFIG_*`, matching `clean_git_in`).
pub(crate) fn git_default_global_config_paths() -> Vec<std::path::PathBuf> {
    let mut paths = Vec::with_capacity(2);
    if let Some(xdg) = git_default_xdg_config_dir() {
        paths.push(xdg.join("git/config"));
    }
    let home = std::env::var_os("HOME").filter(|s| !s.is_empty());
    #[cfg(windows)]
    let home = home.or_else(|| std::env::var_os("USERPROFILE").filter(|s| !s.is_empty()));
    if let Some(h) = home {
        paths.push(std::path::PathBuf::from(h).join(".gitconfig"));
    }
    paths
}

/// Byte-level check for active rules in a Git attributes file. Fails closed on read errors
/// (other than `NotFound`) and handles non-UTF-8 comments/entries without dropping rules.
pub(crate) fn attributes_file_has_rules(path: &Path) -> bool {
    match fs::read(path) {
        Ok(bytes) => bytes.split(|&b| b == b'\n').any(|line| {
            let trimmed = line.trim_ascii();
            !trimmed.is_empty() && !trimmed.starts_with(b"#")
        }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(_) => true,
    }
}

/// Single global Git config file matching `git config --global` precedence:
/// `GIT_CONFIG_GLOBAL` if set (empty disables), else `~/.gitconfig` if it exists, else XDG `git/config`.
pub(crate) fn git_global_config_file() -> Option<std::path::PathBuf> {
    if let Some(g) = std::env::var_os("GIT_CONFIG_GLOBAL") {
        return (!g.is_empty()).then(|| std::path::PathBuf::from(g));
    }
    let paths = git_default_global_config_paths();
    paths.iter().rev().find(|p| p.exists()).cloned()
}

/// Parse a simple Git INI value without backslash escapes; returns `None` on escapes or unclosed quotes.
pub(crate) fn strip_git_cfg_val(raw: &str) -> Option<String> {
    if raw.contains('\\') {
        return None;
    }
    let (mut out, mut in_q, mut end_non_ws) = (String::new(), false, 0usize);
    for ch in raw.trim_start().chars() {
        if ch == '"' {
            in_q = !in_q;
            end_non_ws = out.len();
            continue;
        }
        if !in_q && (ch == '#' || ch == ';') {
            break;
        }
        out.push(ch);
        if in_q || !ch.is_ascii_whitespace() {
            end_non_ws = out.len();
        }
    }
    if in_q {
        return None;
    }
    out.truncate(end_non_ws);
    Some(out)
}

/// Scan a Git INI config file without BOM, `[include]`/`[includeIf]`, inline section syntax, or
/// line continuations. Invokes `f(section_lower, key_lower, opt_raw_value)` for each entry; returns
/// `false` on anything complex so callers safely fall back to native `git`.
pub(crate) fn scan_simple_git_config(raw: &str, mut f: impl FnMut(&str, &str, Option<&str>) -> bool) -> bool {
    if raw.starts_with('\u{feff}') {
        return false;
    }
    let mut sec = String::new();
    for line in raw.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with(['#', ';'])) {
        if line.ends_with('\\') {
            return false;
        }
        if let Some(rest) = line.strip_prefix('[') {
            let Some(inner) = rest.strip_suffix(']') else {
                return false;
            };
            sec = inner.trim().to_ascii_lowercase();
            let head = sec.split(|c: char| c.is_ascii_whitespace() || c == '"' || c == '.').next().unwrap_or("");
            if matches!(head, "include" | "includeif") {
                return false;
            }
            continue;
        }
        let (k, v) = match line.split_once('=') {
            Some((k, v)) => (k, Some(v)),
            None => (line, None),
        };
        if !f(&sec, &k.trim().to_ascii_lowercase(), v) {
            return false;
        }
    }
    true
}

fn scan_git_config_paths(paths: &[std::path::PathBuf], mut f: impl FnMut(&str, &str, Option<&str>) -> bool) -> bool {
    for p in paths {
        let raw = match fs::read_to_string(p) {
            Ok(s) => s,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return false,
        };
        if !scan_simple_git_config(&raw, &mut f) {
            return false;
        }
    }
    true
}

fn scan_effective_git_configs_with(
    base_configs: &[std::path::PathBuf],
    common_config: &Path,
    wt_config: &Path,
    mut f: impl FnMut(&str, &str, Option<&str>) -> bool,
) -> bool {
    if !scan_git_config_paths(base_configs, &mut f) {
        return false;
    }
    let mut wt_enabled = false;
    let common_slice = [common_config.to_path_buf()];
    let ok = scan_git_config_paths(&common_slice, |sec, k, raw_v| {
        if (sec, k) == ("extensions", "worktreeconfig") {
            let v_opt = match raw_v {
                Some(rv) => match strip_git_cfg_val(rv) {
                    Some(s) => Some(s.to_ascii_lowercase()),
                    None => return false,
                },
                None => None,
            };
            match v_opt.as_deref() {
                Some("true" | "1" | "yes" | "on") | None => wt_enabled = true,
                Some("false" | "0" | "no" | "off") => wt_enabled = false,
                _ => return false,
            }
        }
        f(sec, k, raw_v)
    });
    if !ok {
        return false;
    }
    if wt_enabled {
        let wt_slice = [wt_config.to_path_buf()];
        return scan_git_config_paths(&wt_slice, &mut f);
    }
    true
}

/// Scan `/etc/gitconfig` (Linux), default global configs, `common/config`, and (only when
/// `extensions.worktreeConfig` is enabled in `common/config`) `dg/config.worktree` in Git
/// precedence order (ignoring `GIT_CONFIG_*`, matching `clean_git_in`).
fn scan_effective_git_configs(dg: &Path, f: impl FnMut(&str, &str, Option<&str>) -> bool) -> bool {
    let mut base = Vec::with_capacity(3);
    #[cfg(target_os = "linux")]
    base.push(std::path::PathBuf::from("/etc/gitconfig"));
    base.extend(git_default_global_config_paths());
    let common = crate::git_index::common_git_dir(dg);
    scan_effective_git_configs_with(&base, &common.join("config"), &dg.join("config.worktree"), f)
}

fn inspect_git_index_config_with(
    base_configs: &[std::path::PathBuf],
    common_config: &Path,
    wt_config: &Path,
    default_global_attrs: Option<&Path>,
    system_attrs: Option<&Path>,
) -> (bool, bool, bool) {
    let (mut split_enabled, mut custom_expire) = (true, false);
    let (mut attrs_active, mut autocrlf_active, mut eol_active) = (None, false, false);
    let ok = scan_effective_git_configs_with(base_configs, common_config, wt_config, |sec, k, raw_v| {
        if !matches!(
            (sec, k),
            ("core", "splitindex" | "attributesfile" | "autocrlf" | "eol")
                | ("splitindex", "maxpercentchange" | "sharedindexexpire")
        ) {
            return true;
        }
        let v_opt = match raw_v {
            Some(rv) => match strip_git_cfg_val(rv) {
                Some(s) => Some(s.to_ascii_lowercase()),
                None => return false,
            },
            None => None,
        };
        match (sec, k, v_opt.as_deref()) {
            ("core", "splitindex", Some("false" | "0" | "no" | "off")) => split_enabled = false,
            ("core", "splitindex", Some("true" | "1" | "yes" | "on") | None) => split_enabled = true,
            ("core", "splitindex", _) => return false,
            ("splitindex", "maxpercentchange", Some("0")) => split_enabled = false,
            ("splitindex", "sharedindexexpire", _) => custom_expire = true,
            ("core", "attributesfile", None) => attrs_active = Some(true),
            ("core", "attributesfile", Some(v)) => attrs_active = Some(!v.is_empty()),
            ("core", "autocrlf", Some("false" | "0" | "no" | "off")) => autocrlf_active = false,
            ("core", "autocrlf", Some("true" | "1" | "yes" | "on" | "input") | None) => autocrlf_active = true,
            ("core", "autocrlf", _) => return false,
            ("core", "eol", Some("native")) => eol_active = false,
            ("core", "eol", Some("lf" | "crlf")) => eol_active = true,
            ("core", "eol", _) => return false,
            _ => {}
        }
        true
    });
    let has_sys_attrs = system_attrs.is_some_and(attributes_file_has_rules);
    let has_global_attrs = attrs_active.unwrap_or_else(|| default_global_attrs.is_some_and(attributes_file_has_rules));
    let has_transform = !ok || autocrlf_active || eol_active || has_sys_attrs || has_global_attrs;
    (split_enabled, has_transform, custom_expire)
}

/// Inspect effective Git configs (matching `clean_git_in`, which strips `GIT_*`) for settings
/// disabling split-index, customizing expiry, or enabling attributes/CRLF/includes
/// (`split_enabled`, `has_transform`, `custom_expire`). Fails closed on I/O or parse errors.
///
/// Note: `[filter "<driver>"]` sections alone are inert in Git unless matched by an attributes
/// file (`.gitattributes`, `info/attributes`, `core.attributesFile`, default XDG `git/attributes`,
/// or system `/etc/gitattributes`), so they do not disable pure-Rust index writes on repos without
/// attributes.
pub(crate) fn inspect_git_index_config(dg: &Path) -> (bool, bool, bool) {
    let mut base = Vec::with_capacity(3);
    #[cfg(target_os = "linux")]
    base.push(std::path::PathBuf::from("/etc/gitconfig"));
    base.extend(git_default_global_config_paths());
    let common = crate::git_index::common_git_dir(dg);
    let default_global_attrs = git_default_xdg_config_dir().map(|d| d.join("git/attributes"));
    #[cfg(unix)]
    let system_attrs = Some(Path::new("/etc/gitattributes"));
    #[cfg(not(unix))]
    let system_attrs: Option<&Path> = None;
    inspect_git_index_config_with(
        &base,
        &common.join("config"),
        &dg.join("config.worktree"),
        default_global_attrs.as_deref(),
        system_attrs,
    )
}

/// Pure-Rust check matching `clean_git_in` (which strips `GIT_*`) whether Git config declares any
/// `core.excludesFile` other than `managed_path`. Returns `false` to fall back to native `git`.
fn no_external_excludes_configured(dg: &Path, managed_path: &Path) -> bool {
    if !cfg!(target_os = "linux") {
        return false;
    }
    let Some(managed_s) = managed_path.to_str() else {
        return false;
    };
    let managed_canon = managed_path.canonicalize().ok();
    scan_effective_git_configs(dg, |sec, k, raw_v| {
        if sec != "core" || k != "excludesfile" {
            return true;
        }
        let Some(val) = raw_v.and_then(strip_git_cfg_val) else {
            return false;
        };
        val == managed_s
            || (Path::new(&val).is_absolute() && managed_canon.is_some() && Path::new(&val).canonicalize().ok() == managed_canon)
    })
}

/// Keep the user's last setting (including a migrated per-line setting)
/// underneath the managed worktree override. Never inherit our own output.
pub(crate) fn inherited_excludes(dg: &Path, path: &Path) -> Result<Vec<u8>> {
    let default_ignore = || {
        std::env::var_os("XDG_CONFIG_HOME")
            .filter(|v| !v.is_empty())
            .map(std::path::PathBuf::from)
            .or_else(|| {
                let home = std::env::var_os("HOME").filter(|v| !v.is_empty());
                #[cfg(windows)]
                let home = home.or_else(|| std::env::var_os("USERPROFILE"));
                home.map(|v| Path::new(&v).join(".config"))
            })
            .map(|p| p.join("git/ignore"))
    };
    let source = if no_external_excludes_configured(dg, path) {
        default_ignore()
    } else {
        let output = crate::git::clean_git_in(dg).args(["config", "-z", "--path", "--get-all", "core.excludesFile"]).output()?;
        if !matches!(output.status.code(), Some(0 | 1)) {
            bail!("cannot read core.excludesFile: {}", String::from_utf8_lossy(&output.stderr));
        }
        let managed = path.canonicalize().ok();
        std::str::from_utf8(&output.stdout)?
            .split_terminator('\0')
            .rev()
            .map(std::path::PathBuf::from)
            .find(|src| src != path && !(src.is_absolute() && managed.is_some() && src.canonicalize().ok() == managed))
            .or_else(default_ignore)
    };
    let Some(mut src) = source.filter(|s| !s.as_os_str().is_empty()) else {
        return Ok(Vec::new());
    };
    if src.is_relative() {
        let back = fs::read_to_string(dg.join("gitdir"))?;
        let root = dg.join(back.trim());
        src = root.parent().ok_or_else(|| anyhow::anyhow!("invalid worktree backlink"))?.join(src);
    }
    if !src.try_exists()? || src.canonicalize().ok().is_some_and(|p| Some(p) == path.canonicalize().ok()) {
        return Ok(Vec::new());
    }
    if !src.is_file() {
        bail!("invalid core.excludesFile {}", src.display());
    }
    let rules = fs::read(src)?;
    let mut block = format!("{INHERITED_START}\n").into_bytes();
    block.extend_from_slice(&rules);
    if !block.ends_with(b"\n") {
        block.push(b'\n');
    }
    writeln!(block, "{INHERITED_END}")?;
    Ok(block)
}

fn configure_excludes(dg: &Path, path: &Path, enable: bool) -> Result<()> {
    // Avoid spawning Git when `config.worktree` already matches the desired `core.excludesFile` state.
    let wt_cfg = read_non_symlink(&dg.join("config.worktree"), "worktree config")?;
    let key = b"excludesfile";
    if !enable && !wt_cfg.as_ref().is_some_and(|cfg| cfg.windows(key.len()).any(|w| w.eq_ignore_ascii_case(key))) {
        return Ok(());
    }
    if enable
        && let Some(raw_bytes) = wt_cfg.as_deref()
        && let Ok(raw) = std::str::from_utf8(raw_bytes)
        && let Some(want) = path.to_str()
    {
        let mut hits = 0usize;
        let ok = scan_simple_git_config(raw, |sec, k, v| {
            if sec != "core" || k != "excludesfile" {
                return true;
            }
            if v.and_then(strip_git_cfg_val).as_deref() != Some(want) {
                return false;
            }
            hits += 1;
            true
        });
        if ok && hits == 1 {
            return Ok(());
        }
    }
    let mut cmd = crate::git::clean_git_in(dg);
    cmd.args(["config", "--worktree"]);
    if enable {
        cmd.args(["--fixed-value", "--replace-all", "core.excludesFile"]).arg(path).arg(path);
    } else {
        cmd.args(["--fixed-value", "--unset-all", "core.excludesFile"]).arg(path);
    }
    let out = cmd.output()?;
    if !out.status.success() && (enable || out.status.code() != Some(5)) {
        bail!("cannot update worktree excludes: {}", String::from_utf8_lossy(&out.stderr));
    }
    Ok(())
}

/// Maintain a managed block in `<dot_git_dir>/info/exclude` for literal workspace cache paths
/// (directory-only `.gitignore` rules like `/target/` do not ignore managed symlinks).
pub fn sync_git_info_exclude<S: AsRef<str>>(dot_git_dir: &Path, paths: &[S]) -> Result<()> {
    let Ok(dm) = fs::symlink_metadata(dot_git_dir) else {
        return Ok(());
    };
    if dm.file_type().is_symlink() {
        bail!("refusing to write through symlinked Git dir '{}'", dot_git_dir.display());
    }
    if !dm.is_dir() {
        return Ok(());
    }
    let info = dot_git_dir.join("info");
    if fs::symlink_metadata(&info).is_ok_and(|m| m.file_type().is_symlink()) {
        bail!("refusing to write through symlinked Git info dir '{}'", info.display());
    }
    let path = info.join("exclude");
    let linked = dot_git_dir.join("commondir").try_exists()?;
    let (cur, existed) = match read_non_symlink(&path, "Git exclude")? {
        Some(b) => (b, true),
        None => (Vec::new(), false),
    };
    let mut user = Vec::with_capacity(cur.len());
    let mut end = None;
    for line in cur.split_inclusive(|&b| b == b'\n') {
        let trimmed = line.strip_suffix(b"\r\n").or_else(|| line.strip_suffix(b"\n")).unwrap_or(line);
        if let Some(marker) = end {
            if trimmed == marker {
                end = None;
            }
        } else if trimmed == EXCLUDE_START.as_bytes() {
            end = Some(EXCLUDE_END.as_bytes());
        } else if linked && trimmed == INHERITED_START.as_bytes() {
            end = Some(INHERITED_END.as_bytes());
        } else {
            user.extend_from_slice(line);
        }
    }
    if end.is_some() {
        bail!("unterminated exclude block in {}", path.display());
    }
    let entries: std::collections::BTreeSet<String> = paths
        .iter()
        .filter_map(|raw| {
            let p = raw.as_ref().trim_matches('/').trim_start_matches("./").trim_matches('/');
            (!p.is_empty() && p != "." && !p.contains(['\n', '\r'])).then(|| {
                format!(
                    "/{}\n",
                    p.replace('\\', "\\\\").replace('*', "\\*").replace('?', "\\?").replace('[', "\\[").replace(' ', "\\ ")
                )
            })
        })
        .collect();
    let enable = !entries.is_empty() || user.iter().any(|b| !b.is_ascii_whitespace());
    if linked && enable {
        let mut rules = inherited_excludes(dot_git_dir, &path)?;
        rules.append(&mut user);
        user = rules;
    }
    if !entries.is_empty() {
        if !user.is_empty() && !user.ends_with(b"\n") {
            user.push(b'\n');
        }
        user.extend_from_slice(EXCLUDE_START.as_bytes());
        user.push(b'\n');
        for e in entries {
            user.extend_from_slice(e.as_bytes());
        }
        user.extend_from_slice(EXCLUDE_END.as_bytes());
        user.push(b'\n');
    }
    if user != cur {
        fs::create_dir_all(&info)?;
        let tmp = info.join(format!(".exclude.{}.tmp", uuid::Uuid::now_v7().simple()));
        write_atomic_replacing(&tmp, &path, &user, existed, false, None)?;
    }
    if linked {
        configure_excludes(dot_git_dir, &dot_git_dir.canonicalize()?.join("info/exclude"), enable)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_password_after_any_number_of_slashes_is_refused() {
        for url in ["https://u:pw@example.com/p.git", "https:///u:pw@example.com/p.git", "https:////u:pw@h/p", "ssh://u:pw@h/p"] {
            assert!(!origin_url_ok(url), "{url}");
            assert!(!origin_setting_ok(url), "{url}");
        }
        for url in ["https://example.com/p.git", "https://u@example.com/p.git", "git@example.com:p.git", "ssh://git@h:22/p"] {
            assert!(origin_setting_ok(url), "{url}");
        }
    }

    #[test]
    fn the_setting_takes_network_urls_only() {
        for url in [
            "/srv/p.git",
            "./p.git",
            "file:///srv/p.git",
            "git:///srv/p.git",
            "git://",
            "git://:9418/p",
            "ext::sh -c x",
            "peer://h:7421",
            "",
            "https://h/a b",
        ] {
            assert!(!origin_setting_ok(url), "{url}");
        }
    }

    #[test]
    fn only_git_remotes_count() {
        for url in [
            "git@github.com:o/p.git",
            "ssh://git@h/p",
            "git://h/p",
            "https://github.com/o/p",
            "https://h/p.git",
            "/srv/p.git",
            "file:///srv/p",
        ] {
            assert!(is_git_remote_url(url), "{url}");
        }
        for url in [
            "peer://100.77.236.71:7421",
            "https://cloud.layr.ws/v2/p/layr-cloud",
            "layr://cloud.layr.ws",
            "s3://b/p",
            "s3+file:///d",
            "http://10.0.0.1:7420",
        ] {
            assert!(!is_git_remote_url(url), "{url}");
        }
    }

    #[test]
    fn the_remote_sections_go_and_the_others_stay() {
        let text = "[core]\n\tbare = false\n[remote \"origin\"]\n\turl = a\n[diff]\n\tcolor = auto\n[remote \"up\"]\n\turl = b\n[Remote.old]\n\turl = c\n[branch \"main\"]\n\tremote = origin\n";
        assert_eq!(
            without_remotes(text),
            "[core]\n\tbare = false\n[diff]\n\tcolor = auto\n[branch \"main\"]\n\tremote = origin\n"
        );
    }

    #[test]
    fn rendering_skips_unsafe_names_and_urls() {
        let remotes = BTreeMap::from([
            ("origin".to_string(), "git@github.com:o/p.git".to_string()),
            ("bad name".to_string(), "git@h:p.git".to_string()),
            ("q\"".to_string(), "git@h:p.git".to_string()),
            ("secret".to_string(), "https://u:pw@h/p.git".to_string()),
            ("hash".to_string(), "https://h/p.git#x".to_string()),
        ]);
        assert_eq!(
            render_remote_config(&remotes),
            "[remote \"origin\"]\n\turl = git@github.com:o/p.git\n\tfetch = +refs/heads/*:refs/remotes/origin/*\n\tpushurl = layr-push-disabled://use-layr-push\n"
        );
    }

    #[test]
    fn replacing_is_idempotent_and_keeps_core() {
        let core = "[core]\n\trepositoryformatversion = 0\n\tbare = false\n";
        let remotes = BTreeMap::from([("origin".to_string(), "git@github.com:o/p.git".to_string())]);
        let once = with_remotes(core, &remotes);
        assert!(once.starts_with(core));
        assert_eq!(with_remotes(&once, &remotes), once);
        let other = BTreeMap::from([("up".to_string(), "https://h/u.git".to_string())]);
        let moved = with_remotes(&once, &other);
        assert!(moved.starts_with(core) && moved.contains("[remote \"up\"]") && !moved.contains("origin"));
        assert_eq!(with_remotes(&moved, &BTreeMap::new()), core);
        assert_eq!(with_remotes("[core]\n\tbare = false", &BTreeMap::new()), "[core]\n\tbare = false\n");
    }

    #[test]
    fn sync_writes_config_and_git_reads_it() {
        let dir = std::env::temp_dir().join(format!("layr-git-remotes-{}", uuid::Uuid::now_v7().simple()));
        assert!(std::process::Command::new("git").args(["init", "-q"]).arg(&dir).status().unwrap().success());
        let dot_git = dir.join(".git");
        let remotes = BTreeMap::from([("origin".to_string(), "git@github.com:o/p.git".to_string())]);
        assert!(sync_git_config_remotes(&dot_git, &remotes).unwrap());
        assert!(!sync_git_config_remotes(&dot_git, &remotes).unwrap());
        assert!(!dot_git.join("config.lock").exists());
        let out = std::process::Command::new("git").arg("-C").arg(&dir).args(["remote", "-v"]).output().unwrap();
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            "origin\tgit@github.com:o/p.git (fetch)\norigin\tlayr-push-disabled://use-layr-push (push)\n"
        );
        let out = std::process::Command::new("git").arg("-C").arg(&dir).args(["config", "core.bare"]).output().unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "false");
        let push = std::process::Command::new("git").arg("-C").arg(&dir).args(["push", "origin", "HEAD"]).output().unwrap();
        assert!(!push.status.success());
        // A lock held by git makes the sync fail and leaves the file alone.
        fs::write(dot_git.join("config.lock"), "").unwrap();
        assert!(sync_git_config_remotes(&dot_git, &BTreeMap::new()).is_err());
        assert!(fs::read_to_string(dot_git.join("config")).unwrap().contains("[remote \"origin\"]"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sync_git_info_exclude_manages_block_and_preserves_user_rules() {
        let dir = std::env::temp_dir().join(format!("layr-git-exclude-{}", uuid::Uuid::now_v7().simple()));
        let dot_git = dir.join(".git");
        fs::create_dir_all(&dot_git).unwrap();
        // Empty paths does not create info/exclude.
        sync_git_info_exclude(&dot_git, &Vec::<&str>::new()).unwrap();
        assert!(!dot_git.join("info/exclude").exists());
        // Preserves user rules (even without trailing newline or non-UTF-8 bytes), escapes metacharacters, deduplicates, and is idempotent.
        fs::create_dir_all(dot_git.join("info")).unwrap();
        fs::write(dot_git.join("info/exclude"), b"*.bak\n\xffraw").unwrap();
        sync_git_info_exclude(&dot_git, &["target/", "/./target", "out[1]", "my dir", "bad\nline"]).unwrap();
        let want = b"*.bak\n\xffraw\n# layr-managed-caches-start\n/my\\ dir\n/out\\[1]\n/target\n# layr-managed-caches-end\n";
        assert_eq!(fs::read(dot_git.join("info/exclude")).unwrap(), want);
        sync_git_info_exclude(&dot_git, &["target", "out[1]", "my dir"]).unwrap();
        assert_eq!(fs::read(dot_git.join("info/exclude")).unwrap(), want);
        // Clearing managed paths restores user rules cleanly.
        sync_git_info_exclude(&dot_git, &Vec::<&str>::new()).unwrap();
        assert_eq!(fs::read(dot_git.join("info/exclude")).unwrap(), b"*.bak\n\xffraw\n");
        // Unterminated block and symlinked .git / info / exclude fail closed.
        fs::write(dot_git.join("info/exclude"), "*.bak\n# layr-managed-caches-start\n/target\n").unwrap();
        assert!(sync_git_info_exclude(&dot_git, &["target"]).is_err());
        #[cfg(unix)]
        {
            let link_git = dir.join("link.git");
            std::os::unix::fs::symlink(&dot_git, &link_git).unwrap();
            assert!(sync_git_info_exclude(&link_git, &["target"]).is_err());
            let foreign = dir.join("foreign-exclude");
            fs::write(&foreign, "keep\n").unwrap();
            fs::remove_file(dot_git.join("info/exclude")).unwrap();
            std::os::unix::fs::symlink(&foreign, dot_git.join("info/exclude")).unwrap();
            assert!(sync_git_info_exclude(&dot_git, &["target"]).is_err());
            assert_eq!(fs::read_to_string(&foreign).unwrap(), "keep\n");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn inspect_git_index_config_ignores_inert_filter_and_unrelated_escapes() {
        let dir = std::env::temp_dir().join(format!("layr-git-cfg-{}", uuid::Uuid::now_v7().simple()));
        let dg = dir.join(".git");
        fs::create_dir_all(&dg).unwrap();
        let cfg = dg.join("config");
        let wt_cfg = dg.join("config.worktree");
        let xdg_attrs = dir.join("xdg-attributes");
        let sys_attrs = dir.join("sys-attributes");
        let check = || inspect_git_index_config_with(&[], &cfg, &wt_cfg, Some(&xdg_attrs), Some(&sys_attrs));

        // Isolated from host gitconfig: inert `[filter "lfs"]` and escaped `[alias]` allow fast path.
        fs::write(
            &cfg,
            "[core]\n\tsplitIndex = true\n[filter \"lfs\"]\n\tclean = git-lfs clean -- %f\n\tsmudge = git-lfs smudge -- %f\n\trequired = true\n[alias]\n\tl = !echo \\\"ok\\\"\n",
        )
        .unwrap();
        let (split, has_transform, custom_expire) = check();
        assert!(split && !has_transform && !custom_expire);

        // XDG attributes with non-UTF-8 comment + active rule triggers transform; empty core.attributesFile overrides it.
        fs::write(&xdg_attrs, b"# \xff comment\n*.bin filter=lfs\n").unwrap();
        assert!(check().1);
        fs::write(&cfg, "[core]\n\tattributesFile =\n").unwrap();
        assert!(!check().1);

        // System attributes always trigger transform even when core.attributesFile is empty.
        fs::write(&sys_attrs, b"*.dat filter=lfs\n").unwrap();
        assert!(check().1);
        fs::remove_file(&sys_attrs).unwrap();

        // Stale config.worktree is ignored when extensions.worktreeConfig is disabled,
        // and honored when extensions.worktreeConfig = true (including repositoryformatversion = 0).
        fs::write(&cfg, "[core]\n\tattributesFile =\n\tautocrlf = input\n").unwrap();
        fs::write(&wt_cfg, "[core]\n\tautocrlf = false\n").unwrap();
        assert!(check().1, "disabled worktreeConfig must not let stale config.worktree cancel autocrlf");
        fs::write(&cfg, "[core]\n\trepositoryformatversion = 0\n\tattributesFile =\n[extensions]\n\tworktreeConfig = true\n")
            .unwrap();
        fs::write(&wt_cfg, "[core]\n\tautocrlf = input\n").unwrap();
        assert!(check().1, "format 0 repo with worktreeConfig = true must honor config.worktree autocrlf=input");
        fs::write(&cfg, "[core]\n\trepositoryformatversion = 1\n\tattributesFile =\n\tautocrlf = input\n[extensions]\n\tworktreeConfig = true\n").unwrap();
        fs::write(&wt_cfg, "[core]\n\tautocrlf = false\n").unwrap();
        assert!(!check().1, "enabled worktreeConfig applies config.worktree autocrlf=false");
        fs::write(&wt_cfg, "[core]\n\tattributesFile = /tmp/wt-attrs\n").unwrap();
        assert!(check().1, "enabled worktreeConfig applies config.worktree attributesFile");
        fs::remove_file(&wt_cfg).unwrap();

        // Valid autocrlf override clears earlier valid value, but invalid value stays fail-closed.
        fs::write(&cfg, "[core]\n\tattributesFile =\n\tautocrlf = input\n").unwrap();
        assert!(check().1);
        fs::write(&cfg, "[core]\n\tattributesFile =\n\tautocrlf = input\n\tautocrlf = false\n").unwrap();
        assert!(!check().1);
        fs::write(&cfg, "[core]\n\tattributesFile =\n\tautocrlf = bogus\n\tautocrlf = false\n").unwrap();
        assert!(check().1);

        // Backslash escape in an inspected key fails closed even when followed by an empty override.
        fs::write(&cfg, "[core]\n\tattributesFile = C:\\\\attrs\n\tattributesFile =\n").unwrap();
        assert!(check().1);
        let _ = fs::remove_dir_all(&dir);
    }
}
