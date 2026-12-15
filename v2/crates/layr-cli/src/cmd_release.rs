use crate::context::CliCtx;
use anyhow::{anyhow, bail, Context, Result};
use flate2::read::GzDecoder;
use layr_core::{GlobalConfig, LocalPeerConfig};
use layr_net::peer::{sign_request, HEADER_PEER, HEADER_SIG, HEADER_TS};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;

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
    if let Some((origin, project)) = trimmed.rsplit_once("/v2/p/") {
        if !origin.is_empty() && !project.is_empty() && !project.contains('/') {
            return Ok((origin.to_string(), project.to_string()));
        }
    }
    if let Some((origin, project)) = trimmed.rsplit_once("/p/") {
        if !origin.is_empty() && !project.is_empty() && !project.contains('/') {
            return Ok((origin.to_string(), project.to_string()));
        }
    }
    bail!("expected release base URL like https://cloud.layr.ws/p/<project>, got '{url}'")
}

fn read_optional_bearer_token(token_file: Option<&Path>) -> Result<Option<String>> {
    if let Some(p) = token_file {
        let tok = fs::read_to_string(p)
            .with_context(|| format!("reading token file {}", p.display()))?
            .trim()
            .to_string();
        if tok.is_empty() {
            bail!("token file {} is empty", p.display());
        }
        return Ok(Some(tok));
    }
    if let Ok(p) = std::env::var("LAYR_GATEWAY_TOKEN_FILE") {
        if !p.trim().is_empty() {
            if let Ok(raw) = fs::read_to_string(p.trim()) {
                let tok = raw.trim().to_string();
                if !tok.is_empty() {
                    return Ok(Some(tok));
                }
            }
        }
    }
    if let Ok(tok) = std::env::var("LAYR_GATEWAY_TOKEN") {
        let tok = tok.trim().to_string();
        if !tok.is_empty() {
            return Ok(Some(tok));
        }
    }
    Ok(None)
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    hex::encode(h.finalize())
}

fn parse_semver(tag: &str) -> Option<(u64, u64, u64, bool, String)> {
    let rest = tag.strip_prefix('v').unwrap_or(tag);
    let (core, pre) = match rest.split_once('-') {
        Some((c, p)) => (c, Some(p.to_string())),
        None => (rest, None),
    };
    let mut parts = core.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    // Finals (is_final = true) sort above pre-releases (is_final = false).
    Some((major, minor, patch, pre.is_none(), pre.unwrap_or_default()))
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
    let mut dec = GzDecoder::new(tar_gz);
    let mut tar = Vec::new();
    dec.read_to_end(&mut tar)
        .context("decompressing release tar.gz")?;

    let mut pos = 0usize;
    let mut pax_path: Option<String> = None;
    let mut gnu_longname: Option<String> = None;

    while pos + 512 <= tar.len() {
        let hdr = &tar[pos..pos + 512];
        pos += 512;
        if hdr.iter().all(|&b| b == 0) {
            break;
        }
        let typeflag = hdr[156];
        let size_field = std::str::from_utf8(&hdr[124..136])
            .unwrap_or("")
            .trim_matches(|c: char| c == '\0' || c.is_ascii_whitespace());
        let size = if size_field.is_empty() {
            0usize
        } else {
            usize::from_str_radix(size_field, 8)
                .with_context(|| format!("invalid octal tar size '{size_field}'"))?
        };
        let data_end = pos
            .checked_add(size)
            .ok_or_else(|| anyhow!("tar entry size overflow"))?;
        if data_end > tar.len() {
            bail!("truncated tar archive");
        }
        let data = &tar[pos..data_end];
        let padded = (size + 511) & !511;
        pos = pos
            .checked_add(padded)
            .ok_or_else(|| anyhow!("tar entry offset overflow"))?;

        if typeflag == b'x' {
            // PAX extended header: `<len> <key>=<value>\n`
            if let Ok(text) = std::str::from_utf8(data) {
                for line in text.lines() {
                    if let Some((_, kv)) = line.split_once(' ') {
                        if let Some(p) = kv.strip_prefix("path=") {
                            pax_path = Some(p.to_string());
                        }
                    }
                }
            }
            continue;
        }
        if typeflag == b'L' {
            let name = String::from_utf8_lossy(data)
                .trim_end_matches('\0')
                .to_string();
            gnu_longname = Some(name);
            continue;
        }

        let name = if let Some(p) = pax_path.take() {
            gnu_longname = None;
            p
        } else if let Some(p) = gnu_longname.take() {
            p
        } else {
            let raw_name = std::str::from_utf8(&hdr[0..100])
                .unwrap_or("")
                .trim_end_matches('\0');
            let prefix = std::str::from_utf8(&hdr[345..500])
                .unwrap_or("")
                .trim_end_matches('\0');
            if prefix.is_empty() {
                raw_name.to_string()
            } else {
                format!("{prefix}/{raw_name}")
            }
        };

        let is_regular = typeflag == 0 || typeflag == b'0';
        if is_regular {
            let norm = name.trim_start_matches("./");
            if norm == member_basename || norm.ends_with(&format!("/{member_basename}")) {
                return Ok(data.to_vec());
            }
        }
    }

    bail!("release archive did not contain regular file '{member_basename}'")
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
    let local_peer: Option<LocalPeerConfig> = GlobalConfig::load_or_init(&ctx.home)
        .ok()
        .map(|cfg| cfg.peer);
    if token.is_none() && local_peer.is_none() {
        bail!("neither Bearer write token nor local Ed25519 peer identity is available");
    }

    let mut prepared: Vec<(String, Vec<u8>, PublicReleaseFile)> = Vec::with_capacity(files.len());
    for path in &files {
        let name = path
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or_else(|| anyhow!("invalid file name: {}", path.display()))?
            .to_string();
        let bytes = fs::read(path).with_context(|| format!("reading {}", path.display()))?;
        let digest = sha256_hex(&bytes);
        let entry = PublicReleaseFile {
            name: name.clone(),
            size: bytes.len() as u64,
            sha256: digest,
        };
        prepared.push((name, bytes, entry));
    }

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let origin_c = origin.clone();
    let project_c = project.clone();
    let list_result: PublicReleaseList = rt.block_on(async move {
        let origin = origin_c;
        let project = project_c;
        let client = reqwest::Client::builder()
            .pool_max_idle_per_host(16)
            .timeout(std::time::Duration::from_secs(120))
            .build()?;

        // Probe whether the gateway exposes native `/v2/p/<project>/release/<tag>/<file>`
        // or falls back to `/v1/p/<project>/objects/public/release/<tag>/<file>`.
        // Upload the first file first so endpoint detection is deterministic, then upload the rest in parallel.
        let mut iter = prepared.into_iter();
        let first = iter.next().expect("non-empty files");
        let rest: Vec<_> = iter.collect();

        async fn upload_one(
            client: &reqwest::Client,
            origin: &str,
            project: &str,
            tag: &str,
            token: Option<&str>,
            peer: Option<&LocalPeerConfig>,
            name: &str,
            bytes: Vec<u8>,
            use_v2: bool,
        ) -> Result<bool> {
            let v2_path = format!("/v2/p/{project}/release/{tag}/{name}");
            let v2_url = format!("{origin}{v2_path}");
            let v1_url = format!("{origin}/v1/p/{project}/objects/public/release/{tag}/{name}");
            if use_v2 {
                let mut req = client
                    .put(&v2_url)
                    .header("Content-Type", "application/octet-stream")
                    .header("Content-Length", bytes.len().to_string());
                if let Some(tok) = token {
                    req = req.header("Authorization", format!("Bearer {tok}"));
                }
                if let Some(p) = peer {
                    if let Ok(auth) = sign_request(p, "PUT", &v2_path, &bytes) {
                        req = req
                            .header(HEADER_PEER, auth.peer_id)
                            .header(HEADER_TS, auth.ts)
                            .header(HEADER_SIG, auth.sig);
                    }
                }
                let resp = req
                    .body(bytes.clone())
                    .send()
                    .await
                    .with_context(|| format!("PUT {v2_url}"))?;
                let code = resp.status().as_u16();
                if matches!(code, 200 | 201 | 204 | 409 | 412) {
                    return Ok(true);
                }
                if code != 404 && code != 405 {
                    let body = resp.text().await.unwrap_or_default();
                    bail!("PUT {v2_url} failed (HTTP {code}): {body}");
                }
            }
            let Some(tok) = token else {
                bail!("gateway does not expose /v2/p/{project}/release/* and no Bearer token was provided for v1 fallback");
            };
            let resp = client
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
            let body = resp.text().await.unwrap_or_default();
            bail!("PUT {v1_url} failed (HTTP {code}): {body}");
        }

        let mut entries_map: BTreeMap<String, PublicReleaseFile> = BTreeMap::new();
        let use_v2_endpoint = upload_one(
            &client,
            &origin,
            &project,
            &tag,
            token.as_deref(),
            local_peer.as_ref(),
            &first.0,
            first.1,
            true,
        )
        .await?;
        entries_map.insert(first.2.name.clone(), first.2);

        let mut handles = Vec::with_capacity(rest.len());
        for (name, bytes, entry) in rest {
            entries_map.insert(entry.name.clone(), entry);
            let client = client.clone();
            let origin = origin.clone();
            let project = project.clone();
            let tag = tag.clone();
            let token = token.clone();
            let peer = local_peer.clone();
            handles.push(tokio::spawn(async move {
                upload_one(
                    &client,
                    &origin,
                    &project,
                    &tag,
                    token.as_deref(),
                    peer.as_ref(),
                    &name,
                    bytes,
                    use_v2_endpoint,
                )
                .await
            }));
        }
        for h in handles {
            h.await.context("upload task panicked")??;
        }

        let mut merged_state = state;
        if append {
            let list_get_url = format!("{origin}/p/{project}/release/{tag}");
            let resp = client
                .get(&list_get_url)
                .header("Accept", "application/json")
                .header("Cache-Control", "no-cache")
                .send()
                .await;
            if let Ok(r) = resp {
                if r.status().is_success() {
                    if let Ok(existing) = r.json::<PublicReleaseList>().await {
                        if merged_state.is_none() {
                            merged_state = existing.state;
                        }
                        for f in existing.files {
                            entries_map.entry(f.name.clone()).or_insert(f);
                        }
                    }
                }
            }
        }

        let list = PublicReleaseList {
            version: tag.clone(),
            state: merged_state,
            files: entries_map.into_values().collect(),
        };
        let list_bytes = serde_json::to_vec(&list)?;

        let list_path = if use_v2_endpoint {
            format!("/v2/p/{project}/release/{tag}/files.json")
        } else {
            format!("/v1/p/{project}/objects/public/release/{tag}/files.json")
        };
        let list_url = format!("{origin}{list_path}");
        let mut req = client
            .put(&list_url)
            .header("Content-Type", "application/octet-stream")
            .header("Content-Length", list_bytes.len().to_string());
        if let Some(tok) = token.as_deref() {
            req = req.header("Authorization", format!("Bearer {tok}"));
        }
        if use_v2_endpoint {
            if let Some(p) = local_peer.as_ref() {
                if let Ok(auth) = sign_request(p, "PUT", &list_path, &list_bytes) {
                    req = req
                        .header(HEADER_PEER, auth.peer_id)
                        .header(HEADER_TS, auth.ts)
                        .header(HEADER_SIG, auth.sig);
                }
            }
        } else {
            req = req.header("If-None-Match", "*");
        }
        let resp = req
            .body(list_bytes)
            .send()
            .await
            .with_context(|| format!("PUT {list_url}"))?;
        let code = resp.status().as_u16();
        if !matches!(code, 200 | 201 | 204 | 409 | 412) {
            let body = resp.text().await.unwrap_or_default();
            bail!("PUT {list_url} failed (HTTP {code}): {body}");
        }

        Ok::<PublicReleaseList, anyhow::Error>(list)
    })?;

    if ctx.json {
        ctx.emit_json(&serde_json::json!({
            "version": list_result.version,
            "url": format!("{origin}/p/{project}/release/{}", list_result.version),
            "files": list_result.files.len(),
        }))?;
    } else {
        println!(
            "Published {} ({} files) to {origin}/p/{project}/release/{}",
            list_result.version,
            list_result.files.len(),
            list_result.version
        );
    }
    Ok(())
}

/// Self-update the `layr` binary from Layr Cloud (or custom release URL) with SHA-256 verification.
/// Release tags are `v<semver>`. Accept `2.11.3` as well as `v2.11.3`.
fn release_ref(version: Option<&str>) -> String {
    match version.map(str::trim) {
        None | Some("") => "latest".to_string(),
        Some(v) if v.starts_with(|c: char| c.is_ascii_digit()) => format!("v{v}"),
        Some(v) => v.to_string(),
    }
}

pub fn cmd_self_update(
    ctx: &CliCtx,
    source: String,
    version: Option<String>,
    check_only: bool,
    force: bool,
    target: Option<PathBuf>,
) -> Result<()> {
    let base = source.trim().trim_end_matches('/');
    let current = env!("CARGO_PKG_VERSION");
    let platform = host_platform_slug()?;
    let rel_ref = release_ref(version.as_deref());
    let manifest_url = format!("{base}/release/{rel_ref}");

    let client = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(60))
        .build()?;
    let resp = client
        .get(&manifest_url)
        .header("Accept", "application/json")
        .header("Cache-Control", "no-cache")
        .send()
        .with_context(|| format!("GET {manifest_url}"))?;
    if !resp.status().is_success() {
        bail!(
            "failed to query release metadata at {manifest_url}: HTTP {}",
            resp.status().as_u16()
        );
    }
    let list: PublicReleaseList = resp
        .json()
        .with_context(|| format!("parsing release JSON from {manifest_url}"))?;

    let remote_ver = list.version.trim_start_matches('v');
    let cur_parsed = parse_semver(current);
    let rem_parsed = parse_semver(&list.version);
    let needs_update = force
        || version.is_some()
        || match (cur_parsed, rem_parsed) {
            (Some(c), Some(r)) => r > c,
            _ => remote_ver != current,
        };

    if !needs_update {
        if ctx.json {
            ctx.emit_json(&serde_json::json!({
                "updated": false,
                "current": current,
                "latest": list.version,
                "platform": platform,
            }))?;
        } else {
            println!("layr {current} is already up to date (latest: {})", list.version);
        }
        return Ok(());
    }

    if check_only {
        if ctx.json {
            ctx.emit_json(&serde_json::json!({
                "update_available": true,
                "current": current,
                "latest": list.version,
                "platform": platform,
            }))?;
        } else {
            println!(
                "Update available: layr {current} -> {} ({platform})",
                list.version
            );
        }
        return Ok(());
    }

    let suffix = format!("-{platform}.tar.gz");
    let asset = list
        .files
        .iter()
        .find(|f| f.name.ends_with(&suffix))
        .ok_or_else(|| {
            anyhow!(
                "release {} has no archive for platform {platform}",
                list.version
            )
        })?;
    let download_url = format!("{base}/release/{}/{}", list.version, asset.name);
    let dl = client
        .get(&download_url)
        .send()
        .with_context(|| format!("downloading {download_url}"))?;
    if !dl.status().is_success() {
        bail!(
            "failed to download {download_url}: HTTP {}",
            dl.status().as_u16()
        );
    }
    let archive_bytes = dl.bytes()?.to_vec();
    let got_sha = sha256_hex(&archive_bytes);
    if !got_sha.eq_ignore_ascii_case(&asset.sha256) {
        bail!(
            "SHA-256 mismatch for {}: expected {}, got {got_sha}",
            asset.name,
            asset.sha256
        );
    }

    let bin_bytes = extract_tar_gz_member(&archive_bytes, "layr")?;
    let exe_path = match target {
        Some(p) => p,
        None => std::env::current_exe().context("locating current layr executable")?,
    };
    let exe_dir = exe_path
        .parent()
        .ok_or_else(|| anyhow!("executable path has no parent: {}", exe_path.display()))?;
    fs::create_dir_all(exe_dir)?;
    let tmp_path = exe_dir.join(format!(".layr-update-{}.tmp", std::process::id()));
    fs::write(&tmp_path, &bin_bytes)
        .with_context(|| format!("writing staging binary {}", tmp_path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o755))?;
    }

    // Smoke-check the downloaded binary before swapping it into place!
    let verify = Command::new(&tmp_path).arg("version").output();
    match verify {
        Ok(out) if out.status.success() => {
            let stdout = String::from_utf8_lossy(&out.stdout);
            if !stdout.contains(remote_ver) {
                let _ = fs::remove_file(&tmp_path);
                bail!(
                    "downloaded binary reported unexpected version: {}",
                    stdout.trim()
                );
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

    fs::rename(&tmp_path, &exe_path).with_context(|| {
        format!(
            "atomically installing {} -> {}",
            tmp_path.display(),
            exe_path.display()
        )
    })?;

    // Maintain sibling `layr-cc` multicall symlink next to `layr`.
    #[cfg(unix)]
    if let Some(exe_name) = exe_path.file_name() {
        if exe_name == "layr" {
            let cc_link = exe_dir.join("layr-cc");
            if fs::symlink_metadata(&cc_link).is_err() {
                let _ = std::os::unix::fs::symlink(exe_name, &cc_link);
            }
        }
    }

    if ctx.json {
        ctx.emit_json(&serde_json::json!({
            "updated": true,
            "previous": current,
            "version": list.version,
            "platform": platform,
            "path": exe_path.display().to_string(),
            "sha256": asset.sha256,
        }))?;
    } else {
        println!(
            "Updated layr {current} -> {} at {} (verified SHA-256 {})",
            list.version,
            exe_path.display(),
            &asset.sha256[..12]
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::write::GzEncoder;
    use flate2::Compression;
    use std::io::Write;

    #[test]
    fn update_version_accepts_both_spellings() {
        assert_eq!(release_ref(Some("2.11.3")), "v2.11.3");
        assert_eq!(release_ref(Some("v2.11.3")), "v2.11.3");
        assert_eq!(release_ref(None), "latest");
        assert_eq!(release_ref(Some("latest")), "latest");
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
