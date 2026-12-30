use crate::context::CliCtx;
use anyhow::{Context, Result, anyhow, bail};
use flate2::read::GzDecoder;
use layr_core::{GlobalConfig, LocalPeerConfig};
use layr_net::peer::{HEADER_PEER, HEADER_SIG, HEADER_TS, sign_request};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PublicReleaseFile {
    pub name: String,
    pub size: u64,
    pub sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PublicReleaseList {
    pub version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    pub files: Vec<PublicReleaseFile>,
}

/// Parse a project public URL such as `https://cloud.layr.ws/p/layr` or
/// `https://cloud.layr.ws/v2/p/layr` into `(origin, project)`.
pub fn parse_project_release_base(url: &str) -> Result<(String, String)> {
    let trimmed = url.trim().trim_end_matches('/');
    for sep in ["/v2/p/", "/p/"] {
        if let Some((origin, project)) = trimmed.rsplit_once(sep)
            && !origin.is_empty()
            && !project.is_empty()
            && !project.contains('/')
        {
            return Ok((origin.to_string(), project.to_string()));
        }
    }
    bail!("expected release base URL like https://cloud.layr.ws/p/<project>, got '{url}'")
}

fn read_optional_bearer_token(token_file: Option<&Path>) -> Result<Option<String>> {
    if let Some(p) = token_file {
        let tok = fs::read_to_string(p).with_context(|| format!("reading token file {}", p.display()))?.trim().to_string();
        if tok.is_empty() {
            bail!("token file {} is empty", p.display());
        }
        return Ok(Some(tok));
    }
    let from_env_file = std::env::var("LAYR_GATEWAY_TOKEN_FILE")
        .ok()
        .filter(|p| !p.trim().is_empty())
        .and_then(|p| fs::read_to_string(p.trim()).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    Ok(from_env_file.or_else(|| std::env::var("LAYR_GATEWAY_TOKEN").ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty())))
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn parse_semver(tag: &str) -> Option<(u64, u64, u64, bool, String)> {
    let rest = tag.strip_prefix('v').unwrap_or(tag);
    let (core, pre) = rest.split_once('-').map_or((rest, None), |(c, p)| (c, Some(p.to_string())));
    let mut parts = core.split('.');
    let (major, minor, patch) = (parts.next()?.parse().ok()?, parts.next()?.parse().ok()?, parts.next()?.parse().ok()?);
    parts.next().is_none().then(|| (major, minor, patch, pre.is_none(), pre.unwrap_or_default()))
}

pub fn host_platform_slug() -> Result<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => Ok("macos-aarch64"),
        ("linux", "x86_64") => Ok("linux-x86_64"),
        ("linux", "aarch64") => Ok("linux-aarch64"),
        (os, arch) => bail!("unsupported platform for layr self-update: {os}-{arch}"),
    }
}

/// Extract a single file matching `suffix` (e.g. `"/layr"` or `"layr"`) from a `.tar.gz` archive
/// using pure Rust + `flate2` (zero external `tar` dependency).
pub fn extract_tar_gz_member(tar_gz: &[u8], member_basename: &str) -> Result<Vec<u8>> {
    let mut tar = Vec::new();
    GzDecoder::new(tar_gz).read_to_end(&mut tar).context("decompressing release tar.gz")?;
    let (mut pos, mut pax_path, mut gnu_longname) = (0usize, None, None);

    while pos + 512 <= tar.len() {
        let hdr = &tar[pos..pos + 512];
        pos += 512;
        if hdr.iter().all(|&b| b == 0) {
            break;
        }
        let typeflag = hdr[156];
        let size_field =
            std::str::from_utf8(&hdr[124..136]).unwrap_or("").trim_matches(|c: char| c == '\0' || c.is_ascii_whitespace());
        let size = if size_field.is_empty() {
            0
        } else {
            usize::from_str_radix(size_field, 8).with_context(|| format!("invalid octal tar size '{size_field}'"))?
        };
        let data_end = pos.checked_add(size).ok_or_else(|| anyhow!("tar entry size overflow"))?;
        if data_end > tar.len() {
            bail!("truncated tar archive");
        }
        let data = &tar[pos..data_end];
        pos = pos.checked_add((size + 511) & !511).ok_or_else(|| anyhow!("tar entry offset overflow"))?;

        if typeflag == b'x' {
            if let Ok(text) = std::str::from_utf8(data) {
                for line in text.lines() {
                    if let Some((_, kv)) = line.split_once(' ')
                        && let Some(p) = kv.strip_prefix("path=")
                    {
                        pax_path = Some(p.to_string());
                    }
                }
            }
            continue;
        }
        if typeflag == b'L' {
            gnu_longname = Some(String::from_utf8_lossy(data).trim_end_matches('\0').to_string());
            continue;
        }
        let name = if let Some(p) = pax_path.take() {
            gnu_longname = None;
            p
        } else if let Some(p) = gnu_longname.take() {
            p
        } else {
            let raw_name = std::str::from_utf8(&hdr[0..100]).unwrap_or("").trim_end_matches('\0');
            let prefix = std::str::from_utf8(&hdr[345..500]).unwrap_or("").trim_end_matches('\0');
            if prefix.is_empty() { raw_name.to_string() } else { format!("{prefix}/{raw_name}") }
        };
        if matches!(typeflag, 0 | b'0') {
            let norm = name.trim_start_matches("./");
            if norm == member_basename || norm.ends_with(&format!("/{member_basename}")) {
                return Ok(data.to_vec());
            }
        }
    }
    bail!("release archive did not contain regular file '{member_basename}'")
}

struct ReleasePublisher {
    client: reqwest::Client,
    origin: String,
    project: String,
    tag: String,
    token: Option<String>,
    peer: Option<LocalPeerConfig>,
}

impl ReleasePublisher {
    async fn upload(&self, name: &str, bytes: Vec<u8>, use_v2: bool, allow_v1_fallback: bool) -> Result<bool> {
        let v2_path = format!("/v2/p/{}/release/{}/{name}", self.project, self.tag);
        let (v2_url, v1_url) = (
            format!("{}{v2_path}", self.origin),
            format!("{}/v1/p/{}/objects/public/release/{}/{name}", self.origin, self.project, self.tag),
        );
        if use_v2 {
            let mut req = self
                .client
                .put(&v2_url)
                .header("Content-Type", "application/octet-stream")
                .header("Content-Length", bytes.len().to_string());
            if let Some(tok) = self.token.as_deref() {
                req = req.header("Authorization", format!("Bearer {tok}"));
            }
            if let Some(p) = self.peer.as_ref()
                && let Ok(auth) = sign_request(p, "PUT", &v2_path, &bytes)
            {
                req = req.header(HEADER_PEER, auth.peer_id).header(HEADER_TS, auth.ts).header(HEADER_SIG, auth.sig);
            }
            let resp = req.body(bytes.clone()).send().await.with_context(|| format!("PUT {v2_url}"))?;
            let code = resp.status().as_u16();
            if matches!(code, 200 | 201 | 204 | 409 | 412) {
                return Ok(true);
            }
            if !allow_v1_fallback || (code != 404 && code != 405) {
                bail!("PUT {v2_url} failed (HTTP {code}): {}", resp.text().await.unwrap_or_default());
            }
        }
        let Some(tok) = self.token.as_deref() else {
            bail!("gateway does not expose /v2/p/{}/release/* and no Bearer token was provided for v1 fallback", self.project);
        };
        let resp = self
            .client
            .put(&v1_url)
            .header("Authorization", format!("Bearer {tok}"))
            .header("Content-Type", "application/octet-stream")
            .header("Content-Length", bytes.len().to_string())
            .header("If-None-Match", "*")
            .body(bytes)
            .send()
            .await
            .with_context(|| format!("PUT {v1_url}"))?;
        let code = resp.status().as_u16();
        if matches!(code, 200 | 201 | 204 | 409 | 412) {
            return Ok(false);
        }
        bail!("PUT {v1_url} failed (HTTP {code}): {}", resp.text().await.unwrap_or_default())
    }
}

/// Publish public release files directly to Layr Cloud over parallel HTTP/2 without layr-v1 or `.age`.
pub fn cmd_release_publish(
    ctx: &CliCtx,
    tag: String,
    public_url: String,
    token_file: Option<PathBuf>,
    state: Option<String>,
    append: bool,
    files: Vec<PathBuf>,
) -> Result<()> {
    if !tag.starts_with('v') {
        bail!("release tag must start with 'v' (e.g. v2.0.7), got '{tag}'");
    }
    if files.is_empty() {
        bail!("at least one release file is required");
    }
    let (origin, project) = parse_project_release_base(&public_url)?;
    let token = read_optional_bearer_token(token_file.as_deref())?;
    let local_peer = GlobalConfig::load_or_init(&ctx.home).ok().map(|cfg| cfg.peer);
    if token.is_none() && local_peer.is_none() {
        bail!("neither Bearer write token nor local Ed25519 peer identity is available");
    }

    let prepared: Vec<_> = files
        .iter()
        .map(|path| -> Result<_> {
            let name = path
                .file_name()
                .and_then(|s| s.to_str())
                .ok_or_else(|| anyhow!("invalid file name: {}", path.display()))?
                .to_string();
            let bytes = fs::read(path).with_context(|| format!("reading {}", path.display()))?;
            let entry = PublicReleaseFile { name: name.clone(), size: bytes.len() as u64, sha256: sha256_hex(&bytes) };
            Ok((name, bytes, entry))
        })
        .collect::<Result<_>>()?;

    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
    let (origin_c, project_c) = (origin.clone(), project.clone());
    let list_result: PublicReleaseList = rt.block_on(async move {
        let client = layr_net::build_http_client_with_timeouts(std::time::Duration::from_secs(120), None)?;
        let pub_ctx = Arc::new(ReleasePublisher { client, origin: origin_c, project: project_c, tag, token, peer: local_peer });
        let mut iter = prepared.into_iter();
        let first = iter.next().expect("non-empty files");
        let mut entries_map = BTreeMap::new();
        let use_v2 = pub_ctx.upload(&first.0, first.1, true, true).await?;
        entries_map.insert(first.2.name.clone(), first.2);

        let mut handles = Vec::new();
        for (name, bytes, entry) in iter {
            entries_map.insert(entry.name.clone(), entry);
            let p = Arc::clone(&pub_ctx);
            handles.push(tokio::spawn(async move { p.upload(&name, bytes, use_v2, false).await }));
        }
        for h in handles {
            h.await.context("upload task panicked")??;
        }

        let mut merged_state = state;
        if append {
            let list_get_url = format!("{}/p/{}/release/{}", pub_ctx.origin, pub_ctx.project, pub_ctx.tag);
            if let Ok(r) = pub_ctx
                .client
                .get(&list_get_url)
                .header("Accept", "application/json")
                .header("Cache-Control", "no-cache")
                .send()
                .await
                && r.status().is_success()
                && let Ok(existing) = r.json::<PublicReleaseList>().await
            {
                if merged_state.is_none() {
                    merged_state = existing.state;
                }
                for f in existing.files {
                    entries_map.entry(f.name.clone()).or_insert(f);
                }
            }
        }
        let list =
            PublicReleaseList { version: pub_ctx.tag.clone(), state: merged_state, files: entries_map.into_values().collect() };
        pub_ctx.upload("files.json", serde_json::to_vec(&list)?, use_v2, false).await?;
        Ok::<_, anyhow::Error>(list)
    })?;

    ctx.emit_or(
        &serde_json::json!({ "version": list_result.version, "url": format!("{origin}/p/{project}/release/{}", list_result.version), "files": list_result.files.len() }),
        || println!("Published {} ({} files) to {origin}/p/{project}/release/{}", list_result.version, list_result.files.len(), list_result.version),
    )
}

const OFFICIAL_SOURCE: &str = "https://cloud.layr.ws/p/layr";

/// GitHub page with the changes from release `from` to a newer `to`, else with the notes of `to`.
pub(crate) fn changes_url(from: &str, to: &str) -> String {
    let (from, to) = (from.trim_start_matches('v'), to.trim_start_matches('v'));
    let page = match (parse_semver(from), parse_semver(to)) {
        (Some(old), Some(new)) if new > old => format!("compare/v{from}...v{to}"),
        _ => format!("releases/tag/v{to}"),
    };
    format!("https://github.com/ifdotpy/layr/{page}")
}

/// Release tags are `v<semver>`. Accept `2.11.3` as well as `v2.11.3`.
fn release_ref(version: Option<&str>) -> String {
    match version.map(str::trim) {
        None | Some("") => "latest".to_string(),
        Some(v) if v.starts_with(|c: char| c.is_ascii_digit()) => format!("v{v}"),
        Some(v) => v.to_string(),
    }
}

#[derive(clap::Args, Debug, Clone)]
pub struct SelfUpdateArgs {
    #[arg(long, default_value = OFFICIAL_SOURCE)]
    pub source: String,
    #[arg(long)]
    pub version: Option<String>,
    #[arg(long)]
    pub check: bool,
    #[arg(long)]
    pub force: bool,
    #[arg(long)]
    pub target: Option<PathBuf>,
    #[arg(skip)]
    pub quiet: bool,
}

pub fn cmd_self_update(ctx: &CliCtx, args: SelfUpdateArgs) -> Result<()> {
    self_update_install(ctx, args).map(|_| ())
}

/// Download, verify, and atomically install a newer `layr` binary when available.
pub(crate) fn self_update_install(ctx: &CliCtx, args: SelfUpdateArgs) -> Result<Option<PathBuf>> {
    let SelfUpdateArgs { source, version, check: check_only, force, target, quiet } = args;
    let (base, current, platform) = (source.trim().trim_end_matches('/'), env!("CARGO_PKG_VERSION"), host_platform_slug()?);
    let manifest_url = format!("{base}/release/{}", release_ref(version.as_deref()));
    let client = layr_net::build_blocking_http_client(std::time::Duration::from_secs(60), None, false)?;
    let resp = client
        .get(&manifest_url)
        .header("Accept", "application/json")
        .header("Cache-Control", "no-cache")
        .send()
        .with_context(|| format!("GET {manifest_url}"))?;
    if !resp.status().is_success() {
        bail!("failed to query release metadata at {manifest_url}: HTTP {}", resp.status().as_u16());
    }
    let list: PublicReleaseList = resp.json().with_context(|| format!("parsing release JSON from {manifest_url}"))?;
    let remote_ver = list.version.trim_start_matches('v');
    let needs_update = force
        || version.is_some()
        || match (parse_semver(current), parse_semver(&list.version)) {
            (Some(c), Some(r)) => r > c,
            _ => remote_ver != current,
        };
    if !needs_update {
        let reloaded = if !check_only && !quiet && target.is_none() {
            std::env::current_exe()
                .ok()
                .map(|exe| crate::cmd_net::lifecycle::heal_macos_launch_agents_after_update(&ctx.home, &exe))
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        if !quiet {
            let mut payload =
                serde_json::json!({"updated": false, "current": current, "latest": list.version, "platform": platform});
            if !reloaded.is_empty() {
                payload["reloaded_launch_agents"] = serde_json::json!(reloaded);
            }
            ctx.emit_or(&payload, || {
                println!("layr {current} is already up to date (latest: {})", list.version);
                if !reloaded.is_empty() {
                    println!("Reloaded launchd agent(s): {}", reloaded.join(", "));
                }
            })?;
        }
        return Ok(None);
    }
    let changes =
        if base == OFFICIAL_SOURCE { format!("\nChanges: {}", changes_url(current, &list.version)) } else { String::new() };
    if check_only {
        ctx.emit_or(
            &serde_json::json!({"update_available": true, "current": current, "latest": list.version, "platform": platform}),
            || println!("Update available: layr {current} -> {} ({platform}){changes}", list.version),
        )?;
        return Ok(None);
    }
    let suffix = format!("-{platform}.tar.gz");
    let asset = list
        .files
        .iter()
        .find(|f| f.name.ends_with(&suffix))
        .ok_or_else(|| anyhow!("release {} has no archive for platform {platform}", list.version))?;
    let download_url = format!("{base}/release/{}/{}", list.version, asset.name);
    let dl = client.get(&download_url).send().with_context(|| format!("downloading {download_url}"))?;
    if !dl.status().is_success() {
        bail!("failed to download {download_url}: HTTP {}", dl.status().as_u16());
    }
    let archive_bytes = dl.bytes()?.to_vec();
    let got_sha = sha256_hex(&archive_bytes);
    if !got_sha.eq_ignore_ascii_case(&asset.sha256) {
        bail!("SHA-256 mismatch for {}: expected {}, got {got_sha}", asset.name, asset.sha256);
    }
    let bin_bytes = extract_tar_gz_member(&archive_bytes, "layr")?;
    let custom_target = target.is_some();
    let exe_path = match target {
        Some(p) => p,
        None => std::env::current_exe().context("locating current layr executable")?,
    };
    let exe_dir = exe_path.parent().ok_or_else(|| anyhow!("executable path has no parent: {}", exe_path.display()))?;
    fs::create_dir_all(exe_dir)?;
    let tmp_path = exe_dir.join(format!(".layr-update-{}.tmp", std::process::id()));
    fs::write(&tmp_path, &bin_bytes).with_context(|| format!("writing staging binary {}", tmp_path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o755))?;
    }
    match Command::new(&tmp_path).arg("version").output() {
        Ok(out) if out.status.success() => {
            let stdout = String::from_utf8_lossy(&out.stdout);
            if !stdout.contains(remote_ver) {
                let _ = fs::remove_file(&tmp_path);
                bail!("downloaded binary reported unexpected version: {}", stdout.trim());
            }
        }
        Ok(out) => {
            let _ = fs::remove_file(&tmp_path);
            bail!(
                "downloaded binary failed self-check (exit {:?}): {}",
                out.status.code(),
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Err(e) => {
            let _ = fs::remove_file(&tmp_path);
            return Err(e).context("executing downloaded layr binary for verification");
        }
    }
    fs::rename(&tmp_path, &exe_path)
        .with_context(|| format!("atomically installing {} -> {}", tmp_path.display(), exe_path.display()))?;
    #[cfg(unix)]
    if let Some(exe_name) = exe_path.file_name()
        && exe_name == "layr"
    {
        let cc_link = exe_dir.join("layr-cc");
        if fs::symlink_metadata(&cc_link).is_err() {
            let _ = std::os::unix::fs::symlink(exe_name, &cc_link);
        }
    }
    if quiet {
        eprintln!(
            "[layr host] updated layr {current} -> {} at {} (verified SHA-256 {})",
            list.version,
            exe_path.display(),
            &asset.sha256[..12]
        );
        return Ok(Some(exe_path));
    }
    let reloaded = if !custom_target {
        crate::cmd_net::lifecycle::heal_macos_launch_agents_after_update(&ctx.home, &exe_path)
    } else {
        Vec::new()
    };
    let mut payload = serde_json::json!({"updated": true, "previous": current, "version": list.version, "platform": platform, "path": exe_path.display().to_string(), "sha256": asset.sha256});
    if !reloaded.is_empty() {
        payload["reloaded_launch_agents"] = serde_json::json!(reloaded);
    }
    ctx.emit_or(&payload, || {
        println!(
            "Updated layr {current} -> {} at {} (verified SHA-256 {}){changes}",
            list.version,
            exe_path.display(),
            &asset.sha256[..12]
        );
        if !reloaded.is_empty() {
            println!("Reloaded launchd agent(s): {}", reloaded.join(", "));
        }
    })?;
    Ok(Some(exe_path))
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::Compression;
    use flate2::write::GzEncoder;
    use std::io::Write;

    #[test]
    fn update_version_accepts_both_spellings() {
        assert_eq!(release_ref(Some("2.11.3")), "v2.11.3");
        assert_eq!(release_ref(Some("v2.11.3")), "v2.11.3");
        assert_eq!(release_ref(None), "latest");
        assert_eq!(release_ref(Some("latest")), "latest");
    }

    #[test]
    fn changes_url_compares_only_towards_a_newer_release() {
        let page = |from, to| changes_url(from, to).strip_prefix("https://github.com/ifdotpy/layr/").unwrap().to_owned();
        assert_eq!(page("2.22.1", "v2.22.2"), "compare/v2.22.1...v2.22.2");
        assert_eq!(page("2.22.2", "2.22.2"), "releases/tag/v2.22.2");
        assert_eq!(page("2.22.2", "v2.21.0"), "releases/tag/v2.21.0");
    }

    #[test]
    fn parses_project_release_base_urls() {
        assert_eq!(
            parse_project_release_base("https://cloud.layr.ws/p/layr").unwrap(),
            ("https://cloud.layr.ws".into(), "layr".into())
        );
        assert_eq!(
            parse_project_release_base("https://cloud.layr.ws/v2/p/layr/").unwrap(),
            ("https://cloud.layr.ws".into(), "layr".into())
        );
        assert!(parse_project_release_base("https://cloud.layr.ws/layr").is_err());
    }

    #[test]
    fn semver_ordering_prefers_finals_and_higher_versions() {
        assert!(parse_semver("v2.0.7") > parse_semver("2.0.6"));
        assert!(parse_semver("v2.1.0") > parse_semver("v2.0.99"));
        assert!(parse_semver("v2.0.7") > parse_semver("v2.0.7-rc.1"));
        assert_eq!(parse_semver("v2.0.7"), parse_semver("2.0.7"));
    }

    #[test]
    fn extracts_layr_from_ustar_tar_gz() {
        let payload = b"#!/bin/sh\necho layr version 2.0.7\n";
        let mut tar = vec![0u8; 512];
        let name = b"layr-v2.0.7-macos-aarch64/layr";
        tar[..name.len()].copy_from_slice(name);
        let size_oct = format!("{:011o}\0", payload.len());
        tar[124..136].copy_from_slice(size_oct.as_bytes());
        tar[156] = b'0';
        tar.extend_from_slice(payload);
        let pad = (512 - (payload.len() % 512)) % 512;
        tar.resize(tar.len() + pad + 1024, 0);

        let mut enc = GzEncoder::new(Vec::new(), Compression::default());
        enc.write_all(&tar).unwrap();
        let gz = enc.finish().unwrap();

        let extracted = extract_tar_gz_member(&gz, "layr").unwrap();
        assert_eq!(extracted, payload);
    }
}
