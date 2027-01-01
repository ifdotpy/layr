use crate::{cmd_net::lifecycle::heal_macos_launch_agents_after_update, context::CliCtx};
use anyhow::{Context, Result, anyhow, bail};
use flate2::read::GzDecoder;
use http::Method;
use layr_core::{GlobalConfig, LocalPeerConfig};
use layr_net::{
    MeteredHttpClient,
    peer::{HEADER_PEER, HEADER_SIG, HEADER_TS, sign_request},
};
use layr_objects::{
    cost::net_op::release,
    fsutil::lossy,
    fsutil::{sha256_hex, user_exec_cmd},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    env,
    fs::{self, read_to_string},
    io::Read,
    path::{Path, PathBuf},
    str::from_utf8,
    sync::Arc,
    time::Duration,
};
use tokio::runtime::Runtime;

const GET_JSON_HDRS: &[(&str, &str)] = &[("Accept", "application/json"), ("Cache-Control", "no-cache")];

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
        let tok = read_to_string(p).with_context(|| format!("reading token file {}", p.display()))?.trim().to_string();
        if tok.is_empty() {
            bail!("token file {} is empty", p.display());
        }
        return Ok(Some(tok));
    }
    let trim_ne = |s: String| {
        let t = s.trim();
        (!t.is_empty()).then(|| t.to_owned())
    };
    let from_env_file =
        env::var("LAYR_GATEWAY_TOKEN_FILE").ok().and_then(trim_ne).and_then(|p| read_to_string(p).ok()).and_then(trim_ne);
    Ok(from_env_file.or_else(|| env::var("LAYR_GATEWAY_TOKEN").ok().and_then(trim_ne)))
}

fn parse_semver(tag: &str) -> Option<(u64, u64, u64, bool, String)> {
    let rest = tag.strip_prefix('v').unwrap_or(tag);
    let (core, pre) = rest.split_once('-').map_or((rest, None), |(c, p)| (c, Some(p.to_string())));
    let mut parts = core.split('.');
    let (major, minor, patch) = (parts.next()?.parse().ok()?, parts.next()?.parse().ok()?, parts.next()?.parse().ok()?);
    parts.next().is_none().then(|| (major, minor, patch, pre.is_none(), pre.unwrap_or_default()))
}

pub fn host_platform_slug() -> Result<&'static str> {
    match (env::consts::OS, env::consts::ARCH) {
        ("macos", "aarch64") => Ok("macos-aarch64"),
        ("linux", "x86_64") => Ok("linux-x86_64"),
        ("linux", "aarch64") => Ok("linux-aarch64"),
        (os, arch) => bail!("unsupported platform for layr self-update: {os}-{arch}"),
    }
}

const MAX_RELEASE_TAR_BYTES: u64 = 512 << 20;

/// Extract a single file matching `suffix` (e.g. `"/layr"` or `"layr"`) from a `.tar.gz` archive
/// using pure Rust + `flate2` (zero external `tar` dependency).
pub fn extract_tar_gz_member(tar_gz: &[u8], member_basename: &str) -> Result<Vec<u8>> {
    let mut tar = vec![];
    GzDecoder::new(tar_gz).take(MAX_RELEASE_TAR_BYTES + 1).read_to_end(&mut tar).context("decompressing release tar.gz")?;
    if tar.len() as u64 > MAX_RELEASE_TAR_BYTES {
        bail!("release tar.gz exceeds maximum decompressed size ({MAX_RELEASE_TAR_BYTES} bytes)");
    }
    let (mut pos, mut pax_path, mut gnu_longname) = (0usize, None, None);

    while pos + 512 <= tar.len() {
        let hdr = &tar[pos..pos + 512];
        pos += 512;
        if hdr.iter().all(|&b| b == 0) {
            break;
        }
        let field = |r: std::ops::Range<usize>| from_utf8(&hdr[r]).unwrap_or("");
        let typeflag = hdr[156];
        let size_field = field(124..136).trim_matches(|c: char| c == '\0' || c.is_ascii_whitespace());
        let size = if size_field.is_empty() {
            0
        } else {
            usize::from_str_radix(size_field, 8).with_context(|| format!("invalid octal tar size '{size_field}'"))?
        };
        let data_end = pos.checked_add(size).context("tar entry size overflow")?;
        if data_end > tar.len() {
            bail!("truncated tar archive");
        }
        let data = &tar[pos..data_end];
        pos = pos.checked_add((size + 511) & !511).context("tar entry offset overflow")?;

        if typeflag == b'x' {
            if let Ok(text) = from_utf8(data) {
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
            gnu_longname = Some(lossy(data).trim_end_matches('\0').to_string());
            continue;
        }
        let name = if let Some(p) = pax_path.take() {
            gnu_longname = None;
            p
        } else if let Some(p) = gnu_longname.take() {
            p
        } else {
            let (raw_name, prefix) = (field(0..100).trim_end_matches('\0'), field(345..500).trim_end_matches('\0'));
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

fn upload_ok(code: u16) -> bool {
    matches!(code, 200 | 201 | 204 | 409 | 412)
}

struct ReleasePublisher {
    client: MeteredHttpClient,
    origin: String,
    project: String,
    tag: String,
    token: Option<String>,
    peer: Option<LocalPeerConfig>,
}

impl ReleasePublisher {
    async fn put_once(&self, url: &str, hdrs: &[(&str, &str)], bytes: Vec<u8>) -> Result<(u16, String)> {
        let resp =
            self.client.send(release::UPLOAD, Method::PUT, url, hdrs, bytes).await.with_context(|| format!("PUT {url}"))?;
        let code = resp.status().as_u16();
        let body = if upload_ok(code) {
            resp.drain_body().await;
            String::new()
        } else {
            resp.text().await.unwrap_or_default()
        };
        Ok((code, body))
    }

    async fn upload(&self, name: &str, bytes: Vec<u8>, use_v2: bool, allow_v1_fallback: bool) -> Result<bool> {
        let v2_path = format!("/v2/p/{}/release/{}/{name}", self.project, self.tag);
        let bearer = self.token.as_deref().map(|t| format!("Bearer {t}"));
        let len_s = bytes.len().to_string();
        if use_v2 {
            let v2_url = format!("{}{v2_path}", self.origin);
            let auth = self.peer.as_ref().and_then(|p| sign_request(p, "PUT", &v2_path, &bytes).ok());
            let mut hdrs = vec![("Content-Type", "application/octet-stream"), ("Content-Length", len_s.as_str())];
            if let Some(ref b) = bearer {
                hdrs.push(("Authorization", b.as_str()));
            }
            if let Some(ref a) = auth {
                hdrs.extend([(HEADER_PEER, a.peer_id.as_str()), (HEADER_TS, a.ts.as_str()), (HEADER_SIG, a.sig.as_str())]);
            }
            let (code, body) = self.put_once(&v2_url, &hdrs, bytes.clone()).await?;
            if upload_ok(code) {
                return Ok(true);
            }
            if !allow_v1_fallback || !matches!(code, 404 | 405) {
                bail!("PUT {v2_url} failed (HTTP {code}): {body}");
            }
        }
        let Some(ref b) = bearer else {
            bail!("gateway does not expose /v2/p/{}/release/* and no Bearer token was provided for v1 fallback", self.project);
        };
        let v1_url = format!("{}/v1/p/{}/objects/public/release/{}/{name}", self.origin, self.project, self.tag);
        let hdrs = [
            ("Authorization", b.as_str()),
            ("Content-Type", "application/octet-stream"),
            ("Content-Length", len_s.as_str()),
            ("If-None-Match", "*"),
        ];
        let (code, body) = self.put_once(&v1_url, &hdrs, bytes).await?;
        if upload_ok(code) {
            return Ok(false);
        }
        bail!("PUT {v1_url} failed (HTTP {code}): {body}")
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

    let rt = Runtime::new()?;
    let (origin_c, project_c) = (origin.clone(), project.clone());
    let list_result: PublicReleaseList = rt.block_on(async move {
        let client = MeteredHttpClient::new(Duration::from_secs(120), None)?;
        let pub_ctx = Arc::new(ReleasePublisher { client, origin: origin_c, project: project_c, tag, token, peer: local_peer });
        let mut iter = prepared.into_iter();
        let first = iter.next().expect("non-empty files");
        let mut entries_map = BTreeMap::new();
        let use_v2 = pub_ctx.upload(&first.0, first.1, true, true).await?;
        entries_map.insert(first.2.name.clone(), first.2);

        let mut handles = vec![];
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
            if let Ok(r) = pub_ctx.client.send(release::LIST, Method::GET, &list_get_url, GET_JSON_HDRS, vec![]).await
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
        &json!({ "version": list_result.version, "url": format!("{origin}/p/{project}/release/{}", list_result.version), "files": list_result.files.len() }),
        || println!("Published {} ({} files) to {origin}/p/{project}/release/{}", list_result.version, list_result.files.len(), list_result.version),
    )
}

pub(crate) const OFFICIAL_SOURCE: &str = "https://cloud.layr.ws/p/layr";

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

#[derive(clap::Args, Debug, Clone, Default)]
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

fn emit_with_reloaded(ctx: &CliCtx, mut payload: Value, reloaded: Vec<String>, msg: String) -> Result<()> {
    if !reloaded.is_empty() {
        payload["reloaded_launch_agents"] = json!(reloaded);
    }
    ctx.emit_or(&payload, || {
        println!("{msg}");
        if !reloaded.is_empty() {
            println!("Reloaded launchd agent(s): {}", reloaded.join(", "));
        }
    })
}

/// Download, verify, and atomically install a newer `layr` binary when available.
pub(crate) fn self_update_install(ctx: &CliCtx, args: SelfUpdateArgs) -> Result<Option<PathBuf>> {
    let SelfUpdateArgs { source, version, check: check_only, force, target, quiet } = args;
    let (base, current, platform) = (source.trim().trim_end_matches('/'), env!("CARGO_PKG_VERSION"), host_platform_slug()?);
    let manifest_url = format!("{base}/release/{}", release_ref(version.as_deref()));
    let client = MeteredHttpClient::new(Duration::from_secs(60), None)?;
    let resp = client
        .send_blocking(release::LIST, Method::GET, &manifest_url, GET_JSON_HDRS, vec![])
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
        if !quiet {
            let reloaded = (!check_only && target.is_none())
                .then(|| env::current_exe().ok().map(|exe| heal_macos_launch_agents_after_update(&ctx.home, &exe)))
                .flatten()
                .unwrap_or_default();
            emit_with_reloaded(
                ctx,
                json!({"updated": false, "current": current, "latest": list.version, "platform": platform}),
                reloaded,
                format!("layr {current} is already up to date (latest: {})", list.version),
            )?;
        }
        return Ok(None);
    }
    let changes =
        if base == OFFICIAL_SOURCE { format!("\nChanges: {}", changes_url(current, &list.version)) } else { String::new() };
    if check_only {
        ctx.emit_or(
            &json!({"update_available": true, "current": current, "latest": list.version, "platform": platform}),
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
    let dl = client
        .send_blocking(release::DOWNLOAD, Method::GET, &download_url, &[], vec![])
        .with_context(|| format!("downloading {download_url}"))?;
    if !dl.status().is_success() {
        bail!("failed to download {download_url}: HTTP {}", dl.status().as_u16());
    }
    let archive_bytes = dl.bytes();
    let got_sha = sha256_hex(&archive_bytes);
    if !got_sha.eq_ignore_ascii_case(&asset.sha256) {
        bail!("SHA-256 mismatch for {}: expected {}, got {got_sha}", asset.name, asset.sha256);
    }
    let bin_bytes = extract_tar_gz_member(&archive_bytes, "layr")?;
    let custom_target = target.is_some();
    let exe_path = match target {
        Some(p) => p,
        None => env::current_exe().context("locating current layr executable")?,
    };
    let exe_dir = exe_path.parent().ok_or_else(|| anyhow!("executable path has no parent: {}", exe_path.display()))?;
    fs::create_dir_all(exe_dir)?;
    let nonce = &layr_objects::fsutil::sha256_hex(&layr_objects::LayerKey::generate().0)[..16];
    let tmp_path = exe_dir.join(format!(".layr-update-{}-{nonce}.tmp", std::process::id()));
    {
        use std::io::Write;
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)
            .with_context(|| format!("creating staging binary {}", tmp_path.display()))?;
        f.write_all(&bin_bytes).with_context(|| format!("writing staging binary {}", tmp_path.display()))?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o755))?;
    }
    let verify = (|| -> Result<()> {
        let out =
            user_exec_cmd(&tmp_path).arg("version").output().context("executing downloaded layr binary for verification")?;
        if !out.status.success() {
            bail!("downloaded binary failed self-check (exit {:?}): {}", out.status.code(), lossy(&out.stderr).trim());
        }
        let stdout = lossy(&out.stdout);
        if !stdout.contains(remote_ver) {
            bail!("downloaded binary reported unexpected version: {}", stdout.trim());
        }
        Ok(())
    })();
    if let Err(e) = verify {
        let _ = fs::remove_file(&tmp_path);
        return Err(e);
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
    let reloaded = if !custom_target { heal_macos_launch_agents_after_update(&ctx.home, &exe_path) } else { vec![] };
    emit_with_reloaded(
        ctx,
        json!({"updated": true, "previous": current, "version": list.version, "platform": platform, "path": exe_path.display().to_string(), "sha256": asset.sha256}),
        reloaded,
        format!(
            "Updated layr {current} -> {} at {} (verified SHA-256 {}){changes}",
            list.version,
            exe_path.display(),
            &asset.sha256[..12]
        ),
    )?;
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

    #[test]
    fn extract_tar_gz_member_rejects_oversized_gzip_stream() {
        // Compress a 1 MiB zero payload into a tiny gzip stream, then test a 513 MiB tar header claim.
        let mut tar = vec![0u8; 512];
        let name = b"layr";
        tar[..name.len()].copy_from_slice(name);
        let huge_oct = format!("{:011o}\0", (513u64 << 20));
        tar[124..136].copy_from_slice(huge_oct.as_bytes());
        tar[156] = b'0';
        let mut enc = GzEncoder::new(Vec::new(), Compression::default());
        enc.write_all(&tar).unwrap();
        let gz = enc.finish().unwrap();
        assert!(extract_tar_gz_member(&gz, "layr").is_err(), "oversized tar member must be rejected");
    }
}
