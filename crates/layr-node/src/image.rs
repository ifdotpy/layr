//! Phase 2: Zero-Docker OCI image composition (`layr image compose`) directly into chunked
//! EROFS v1 CAS trees + 2 KiB OCI v1.1 manifest publishing to ECR / OCI registries.
//!
//! Composes one or more directories or tar layers into a single 64 KiB chunked EROFS image,
//! pushes only new chunks to `layr-peer` / S3, and publishes a tiny OCI manifest carrying
//! `containerd.io/snapshot/layr.*` annotations so `layr-snapshotter` on EKS AL2023 mounts
//! the rootfs via lazy-paged NBD+EROFS in `<50 ms` without downloading multi-GB tarballs.

use crate::{
    block_store::{peer_client_from_url, push_tree_closure_to_peer},
    erofs::{DEFAULT_IMAGE_CHUNK_SIZE, build_erofs_tree_to_pool},
};
use anyhow::{Context, Result, anyhow, bail};
use base64::Engine as _;
use http::Method;
use layr_core::now_unix;
use layr_net::{MeteredHttpClient, run_aws};
use layr_objects::{ObjectPool, cost::net_op::oci, fsutil::sha256_hex};
use serde::{Deserialize, Serialize};
use serde_json::{json, to_vec};
#[cfg(unix)]
use std::os::unix::fs::symlink;
use std::{
    collections::BTreeMap,
    env, fs,
    io::Write,
    path::{Path, PathBuf},
    process,
    time::{Duration, Instant},
};

pub const ANNO_LAYR_TREE_ID: &str = "containerd.io/snapshot/layr.tree_id";
pub const ANNO_LAYR_PROJECT: &str = "containerd.io/snapshot/layr.project";
pub const ANNO_LAYR_PEER: &str = "containerd.io/snapshot/layr.peer";
pub const ANNO_LAYR_S3: &str = "containerd.io/snapshot/layr.s3";
pub const ANNO_LAYR_TOTAL_BYTES: &str = "containerd.io/snapshot/layr.total_bytes";

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ImageComposeSpec {
    pub layers: Vec<PathBuf>,
    pub project: String,
    pub arch: String,
    pub os: String,
    pub entrypoint: Vec<String>,
    pub cmd: Vec<String>,
    pub env: Vec<String>,
    pub workdir: String,
    pub user: String,
    pub peer_url: Option<String>,
    pub s3_url: Option<String>,
    pub oci_ref: Option<String>,
    pub oci_auth_token: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ImageComposeReport {
    pub tree_id: String,
    pub total_bytes: u64,
    pub file_count: u64,
    pub chunk_count: usize,
    pub chunks_pushed: usize,
    pub oci_manifest_digest: Option<String>,
    pub oci_ref: Option<String>,
    pub compose_ms: u64,
    pub push_ms: u64,
}

/// Compose `spec.layers` (directories or `.tar`/`.tar.gz` archives) into a single EROFS v1
/// chunked CAS image, push chunks to `layr-peer`, and optionally publish a 2 KiB OCI v1.1
/// manifest to ECR/OCI registry.
pub fn compose_and_publish_image(layr_home: &Path, pool: &ObjectPool, spec: &ImageComposeSpec) -> Result<ImageComposeReport> {
    let t0 = Instant::now();
    if spec.layers.is_empty() {
        bail!("at least one --layer directory or tar archive is required");
    }

    // If a single directory is provided, compile EROFS directly with zero temp copy!
    let temp_stage: Option<PathBuf>;
    let root_dir = if spec.layers.len() == 1 && spec.layers[0].is_dir() {
        temp_stage = None;
        spec.layers[0].clone()
    } else {
        let nonce = &layr_objects::fsutil::sha256_hex(&layr_objects::LayerKey::generate().0)[..16];
        let stage = env::temp_dir().join(format!("layr-img-compose-{}-{nonce}", process::id()));
        fs::create_dir(&stage)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&stage, fs::Permissions::from_mode(0o700))?;
        }
        let prep = (|| -> Result<()> {
            for layer in &spec.layers {
                if layer.is_dir() {
                    copy_dir_merge(layer, &stage)?;
                } else if layer.is_file() {
                    extract_tar_layer_safe(layer, &stage)?;
                } else {
                    bail!("layer path does not exist: {}", layer.display());
                }
            }
            Ok(())
        })();
        if let Err(e) = prep {
            let _ = fs::remove_dir_all(&stage);
            return Err(e);
        }
        temp_stage = Some(stage.clone());
        stage
    };

    let baseline = now_unix().saturating_sub(2).max(1);
    let build_res = build_erofs_tree_to_pool(&root_dir, baseline, 0, 0, DEFAULT_IMAGE_CHUNK_SIZE, None, pool);
    if let Some(st) = temp_stage {
        let _ = fs::remove_dir_all(st);
    }
    let rep = build_res?;
    let compose_ms = t0.elapsed().as_millis() as u64;

    let t_push = Instant::now();
    let mut chunks_pushed = 0usize;
    if let Some(ref peer_url) = spec.peer_url {
        let client = peer_client_from_url(layr_home, peer_url)?.context("image peer push requires peer:// or layr:// remote")?;
        chunks_pushed = push_tree_closure_to_peer(pool, client, rep.tree_id, None)?;
    }

    let oci_manifest_digest = spec
        .oci_ref
        .as_deref()
        .map(|oci_ref| push_layr_oci_manifest(oci_ref, spec, &rep.tree_id.to_hex(), rep.manifest.total_bytes))
        .transpose()?;
    let push_ms = t_push.elapsed().as_millis() as u64;

    Ok(ImageComposeReport {
        tree_id: rep.tree_id.to_hex(),
        total_bytes: rep.manifest.total_bytes,
        file_count: rep.manifest.file_count,
        chunk_count: rep.chunk_count,
        chunks_pushed,
        oci_manifest_digest,
        oci_ref: spec.oci_ref.clone(),
        compose_ms,
        push_ms,
    })
}

fn remove_existing_non_dir(path: &Path) -> Result<()> {
    if let Ok(md) = fs::symlink_metadata(path)
        && (md.file_type().is_symlink() || !md.is_dir())
    {
        fs::remove_file(path)?;
    }
    Ok(())
}

fn remove_existing_any(path: &Path) -> Result<()> {
    if let Ok(md) = fs::symlink_metadata(path) {
        if md.is_dir() && !md.file_type().is_symlink() {
            fs::remove_dir_all(path)?;
        } else {
            fs::remove_file(path)?;
        }
    }
    Ok(())
}

fn copy_dir_merge(src: &Path, dst: &Path) -> Result<()> {
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let sp = entry.path();
        let dp = dst.join(entry.file_name());
        let ft = entry.file_type()?;
        if ft.is_symlink() {
            let target = fs::read_link(&sp)?;
            remove_existing_any(&dp)?;
            #[cfg(unix)]
            symlink(&target, &dp)?;
            #[cfg(not(unix))]
            {
                let _ = target;
                anyhow::bail!("symlinks unsupported on this OS");
            }
        } else if ft.is_dir() {
            remove_existing_non_dir(&dp)?;
            fs::create_dir_all(&dp)?;
            copy_dir_merge(&sp, &dp)?;
        } else if ft.is_file() {
            remove_existing_any(&dp)?;
            fs::copy(&sp, &dp)?;
        }
    }
    Ok(())
}

fn safe_stage_target(stage: &Path, raw_rel: &str) -> Result<Option<PathBuf>> {
    let trimmed = raw_rel.trim_start_matches("./").trim_end_matches('/');
    if trimmed.is_empty() || trimmed == "." {
        return Ok(None);
    }
    if trimmed.starts_with('/') || trimmed.contains('\0') || trimmed.contains('\\') {
        bail!("unsafe tar layer entry path '{raw_rel}'");
    }
    let mut cur = stage.to_path_buf();
    for c in Path::new(trimmed).components() {
        match c {
            std::path::Component::Normal(seg) => cur.push(seg),
            _ => bail!("unsafe tar layer entry path '{raw_rel}'"),
        }
    }
    Ok(Some(cur))
}

fn ensure_stage_ancestors_no_symlink(stage: &Path, target: &Path) -> Result<()> {
    let mut cur = stage.to_path_buf();
    if let Ok(rel) = target.strip_prefix(stage)
        && let Some(parent) = rel.parent()
    {
        for comp in parent.components() {
            cur.push(comp);
            remove_existing_non_dir(&cur)?;
            if fs::symlink_metadata(&cur).is_err() {
                fs::create_dir(&cur)?;
            }
        }
    }
    Ok(())
}

fn extract_tar_layer_safe(layer: &Path, stage: &Path) -> Result<()> {
    use std::io::Read;
    const MAX_LAYER_TAR_BYTES: u64 = 1 << 30;
    let raw = fs::read(layer).with_context(|| format!("read tar layer {}", layer.display()))?;
    let tar = if raw.starts_with(&[0x1f, 0x8b]) {
        let mut buf = Vec::new();
        flate2::read::GzDecoder::new(raw.as_slice())
            .take(MAX_LAYER_TAR_BYTES + 1)
            .read_to_end(&mut buf)
            .with_context(|| format!("decompress tar.gz layer {}", layer.display()))?;
        if buf.len() as u64 > MAX_LAYER_TAR_BYTES {
            bail!("tar.gz layer {} exceeds size limit", layer.display());
        }
        buf
    } else {
        if raw.len() as u64 > MAX_LAYER_TAR_BYTES {
            bail!("tar layer {} exceeds size limit", layer.display());
        }
        raw
    };
    let (mut pos, mut gnu_longname, mut gnu_longlink): (usize, Option<String>, Option<String>) = (0, None, None);
    while pos + 512 <= tar.len() {
        let hdr = &tar[pos..pos + 512];
        pos += 512;
        if hdr.iter().all(|&b| b == 0) {
            break;
        }
        let cstr = |r: std::ops::Range<usize>| {
            let s = &hdr[r];
            let end = s.iter().position(|&b| b == 0).unwrap_or(s.len());
            String::from_utf8_lossy(&s[..end]).into_owned()
        };
        let typeflag = hdr[156];
        let size_s = cstr(124..136).trim().to_owned();
        let size = if size_s.is_empty() { 0 } else { usize::from_str_radix(&size_s, 8)? };
        let data_end = pos.checked_add(size).context("tar entry size overflow")?;
        if data_end > tar.len() {
            bail!("truncated tar layer {}", layer.display());
        }
        let data = &tar[pos..data_end];
        pos = pos.checked_add(size.div_ceil(512) * 512).context("tar entry pad overflow")?;
        if typeflag == b'L' {
            gnu_longname = Some(String::from_utf8_lossy(data).trim_end_matches('\0').to_owned());
            continue;
        }
        if typeflag == b'K' {
            gnu_longlink = Some(String::from_utf8_lossy(data).trim_end_matches('\0').to_owned());
            continue;
        }
        let name = gnu_longname.take().unwrap_or_else(|| {
            let pfx = cstr(345..500);
            let n = cstr(0..100);
            if pfx.is_empty() { n } else { format!("{pfx}/{n}") }
        });
        let linkname = gnu_longlink.take().unwrap_or_else(|| cstr(157..257));
        if matches!(typeflag, b'x' | b'g') {
            continue;
        }
        let Some(target) = safe_stage_target(stage, &name)? else { continue };
        ensure_stage_ancestors_no_symlink(stage, &target)?;
        match typeflag {
            b'5' => {
                remove_existing_non_dir(&target)?;
                fs::create_dir_all(&target)?;
            }
            b'2' => {
                remove_existing_any(&target)?;
                #[cfg(unix)]
                symlink(&linkname, &target)?;
                #[cfg(not(unix))]
                bail!("symlinks unsupported on this OS");
            }
            0 | b'0' => {
                remove_existing_any(&target)?;
                fs::write(&target, data)?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let mode_s = cstr(100..108).trim().to_owned();
                    if let Ok(m) = u32::from_str_radix(&mode_s, 8) {
                        let _ = fs::set_permissions(&target, fs::Permissions::from_mode(m & 0o0777));
                    }
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn sha256_digest(bytes: &[u8]) -> String {
    format!("sha256:{}", sha256_hex(bytes))
}

fn oci_headers<'a>(ct: Option<&'a str>, auth: Option<&'a str>) -> Vec<(&'a str, &'a str)> {
    let mut h = Vec::with_capacity(2);
    if let Some(c) = ct {
        h.push(("Content-Type", c));
    }
    if let Some(a) = auth {
        h.push(("Authorization", a));
    }
    h
}

/// Build a tiny valid empty gzipped tar layer (~120 bytes) + OCI config + 2 KiB OCI v1.1 manifest
/// carrying `containerd.io/snapshot/layr.*` annotations, and push to any OCI registry (incl. ECR).
pub fn build_layr_oci_artifacts(
    spec: &ImageComposeSpec,
    tree_id: &str,
    total_bytes: u64,
) -> Result<(Vec<u8>, String, Vec<u8>, String, Vec<u8>, String)> {
    let empty_tar = vec![0u8; 1024];
    let diff_id = sha256_digest(&empty_tar);
    let mut gz_enc = flate2::write::GzEncoder::new(vec![], flate2::Compression::default());
    gz_enc.write_all(&empty_tar)?;
    let layer_gz = gz_enc.finish()?;
    let layer_digest = sha256_digest(&layer_gz);

    let env = if spec.env.is_empty() {
        vec!["PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".into()]
    } else {
        spec.env.clone()
    };
    let mut config_obj = json!({
        "architecture": spec.arch, "os": spec.os,
        "config": { "Env": env, "WorkingDir": spec.workdir, "User": spec.user },
        "rootfs": { "type": "layers", "diff_ids": [diff_id] },
    });
    if !spec.entrypoint.is_empty() {
        config_obj["config"]["Entrypoint"] = json!(spec.entrypoint);
    }
    if !spec.cmd.is_empty() {
        config_obj["config"]["Cmd"] = json!(spec.cmd);
    }
    let config_bytes = to_vec(&config_obj)?;
    let config_digest = sha256_digest(&config_bytes);

    let mut annos: BTreeMap<_, _> = BTreeMap::from([
        (ANNO_LAYR_TREE_ID, tree_id.into()),
        (ANNO_LAYR_PROJECT, spec.project.clone()),
        (ANNO_LAYR_TOTAL_BYTES, total_bytes.to_string()),
    ]);
    if let Some(ref p) = spec.peer_url {
        annos.insert(ANNO_LAYR_PEER, p.clone());
    }
    if let Some(ref s) = spec.s3_url {
        annos.insert(ANNO_LAYR_S3, s.clone());
    }

    let manifest = json!({
        "schemaVersion": 2, "mediaType": "application/vnd.oci.image.manifest.v1+json",
        "config": { "mediaType": "application/vnd.oci.image.config.v1+json", "digest": config_digest, "size": config_bytes.len() },
        "layers": [{ "mediaType": "application/vnd.oci.image.layer.v1.tar+gzip", "digest": layer_digest, "size": layer_gz.len(), "annotations": annos }],
        "annotations": annos,
    });
    let manifest_bytes = to_vec(&manifest)?;
    let manifest_digest = sha256_digest(&manifest_bytes);
    Ok((layer_gz, layer_digest, config_bytes, config_digest, manifest_bytes, manifest_digest))
}

fn is_loopback_oci_host(host: &str) -> bool {
    host == "localhost"
        || host.starts_with("localhost:")
        || host == "127.0.0.1"
        || host.starts_with("127.0.0.1:")
        || host == "[::1]"
        || host.starts_with("[::1]:")
}

fn is_strict_ecr_host(host: &str) -> bool {
    let host_no_port = host.split(':').next().unwrap_or(host);
    let parts: Vec<_> = host_no_port.split('.').collect();
    parts.len() == 6
        && parts[0].len() == 12
        && parts[0].bytes().all(|b| b.is_ascii_digit())
        && parts[1] == "dkr"
        && parts[2] == "ecr"
        && !parts[3].is_empty()
        && parts[3].len() <= 32
        && parts[3].bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && parts[4] == "amazonaws"
        && parts[5] == "com"
}

fn resolve_oci_put_url(base: &str, loc: &str, digest: &str) -> Result<(String, bool)> {
    let sep = if loc.contains('?') { '&' } else { '?' };
    if loc.starts_with("http://") || loc.starts_with("https://") {
        let same_origin = loc.strip_prefix(base).is_some_and(|rest| rest.is_empty() || rest.starts_with(['/', '?']));
        Ok((format!("{loc}{sep}digest={digest}"), same_origin))
    } else if loc.starts_with('/') && !loc.starts_with("//") {
        Ok((format!("{base}{loc}{sep}digest={digest}"), true))
    } else {
        bail!("OCI upload init returned unsafe relative Location '{loc}'");
    }
}

fn push_layr_oci_manifest(oci_ref: &str, spec: &ImageComposeSpec, tree_id: &str, total_bytes: u64) -> Result<String> {
    let (host, rest) =
        oci_ref.split_once('/').ok_or_else(|| anyhow!("OCI ref must be <registry>/<repo>:<tag>, got '{oci_ref}'"))?;
    let (repo, tag) = rest.rsplit_once(':').unwrap_or((rest, "latest"));
    let scheme = if is_loopback_oci_host(host) { "http" } else { "https" };
    let base = format!("{scheme}://{host}");

    let (layer_gz, layer_digest, config_bytes, config_digest, manifest_bytes, manifest_digest) =
        build_layr_oci_artifacts(spec, tree_id, total_bytes)?;
    let auth = resolve_oci_auth_header(host, spec.oci_auth_token.as_deref())?;
    let client = MeteredHttpClient::new(Duration::from_secs(60), None)?;

    upload_oci_blob(&client, &base, repo, &layer_digest, &layer_gz, auth.as_deref())?;
    upload_oci_blob(&client, &base, repo, &config_digest, &config_bytes, auth.as_deref())?;

    let manifest_url = format!("{base}/v2/{repo}/manifests/{tag}");
    let hdrs = oci_headers(Some("application/vnd.oci.image.manifest.v1+json"), auth.as_deref());
    client
        .send_blocking(oci::MANIFEST_PUT, Method::PUT, &manifest_url, &hdrs, manifest_bytes)?
        .ensure_ok("OCI manifest push failed")?;
    Ok(manifest_digest)
}

fn upload_oci_blob(
    client: &MeteredHttpClient,
    base: &str,
    repo: &str,
    digest: &str,
    data: &[u8],
    auth: Option<&str>,
) -> Result<()> {
    let head_url = format!("{base}/v2/{repo}/blobs/{digest}");
    let auth_hdrs = oci_headers(None, auth);
    if client.send_blocking(oci::BLOB_HEAD, Method::HEAD, &head_url, &auth_hdrs, vec![]).is_ok_and(|r| r.status().is_success()) {
        return Ok(());
    }

    let start_url = format!("{base}/v2/{repo}/blobs/uploads/");
    let sresp = client
        .send_blocking(oci::BLOB_UPLOAD, Method::POST, &start_url, &auth_hdrs, vec![])?
        .ensure_ok("OCI upload init failed")?;
    let loc = sresp.header("location").context("OCI upload init response missing Location header")?.trim();
    let (put_url, send_auth) = resolve_oci_put_url(base, loc, digest)?;
    let put_hdrs = oci_headers(Some("application/octet-stream"), send_auth.then_some(auth).flatten());
    client.send_blocking(oci::BLOB_UPLOAD, Method::PUT, &put_url, &put_hdrs, data.to_vec())?.ensure_ok("OCI blob PUT failed")?;
    Ok(())
}

fn resolve_oci_auth_header(host: &str, explicit_token: Option<&str>) -> Result<Option<String>> {
    let basic = |tok: &str| format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(format!("AWS:{tok}")));
    if let Some(tok) = explicit_token {
        return Ok(Some(if tok.starts_with("Basic ") || tok.starts_with("Bearer ") { tok.to_owned() } else { basic(tok) }));
    }
    if let Ok(tok) = env::var("LAYR_OCI_TOKEN")
        && !tok.is_empty()
    {
        return Ok(Some(basic(&tok)));
    }
    // Auto-fetch ECR auth token only if host strictly matches `<12-digit-acct>.dkr.ecr.<region>.amazonaws.com`
    if is_strict_ecr_host(host) {
        let region = host.split(':').next().unwrap_or(host).split('.').nth(3).unwrap_or_default();
        let out = run_aws(&["ecr", "get-login-password", "--region", region], &[]);
        if let Ok(o) = out
            && o.status.success()
        {
            let pw = String::from_utf8_lossy(&o.stdout).trim().to_string();
            if !pw.is_empty() {
                return Ok(Some(basic(&pw)));
            }
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oci_host_and_location_checks_fail_closed() {
        assert!(is_loopback_oci_host("localhost"));
        assert!(is_loopback_oci_host("127.0.0.1:5000"));
        assert!(is_loopback_oci_host("[::1]:5000"));
        assert!(!is_loopback_oci_host("localhost.attacker.example"));
        assert!(!is_loopback_oci_host("127.0.0.1.attacker.example"));

        assert!(is_strict_ecr_host("123456789012.dkr.ecr.us-east-1.amazonaws.com"));
        assert!(!is_strict_ecr_host("123456789012.dkr.ecr.us-east-1.elb.amazonaws.com"));
        assert!(!is_strict_ecr_host("not12digits.dkr.ecr.us-east-1.amazonaws.com"));
        assert!(!is_strict_ecr_host("123456789012.dkr.ecr.us-east-1.amazonaws.com.evil.com"));

        assert!(resolve_oci_put_url("https://reg.example", "@evil.example/x", "sha256:aa").is_err());
        assert!(resolve_oci_put_url("https://reg.example", "//evil.example/x", "sha256:aa").is_err());
        assert_eq!(
            resolve_oci_put_url("https://reg.example", "/v2/u/1", "sha256:aa").unwrap(),
            ("https://reg.example/v2/u/1?digest=sha256:aa".into(), true)
        );
        assert_eq!(
            resolve_oci_put_url("https://reg.example", "https://other.example/u/1", "sha256:aa").unwrap(),
            ("https://other.example/u/1?digest=sha256:aa".into(), false)
        );
    }

    #[cfg(unix)]
    #[test]
    fn copy_dir_merge_and_tar_extract_refuse_symlink_escape() {
        let base = env::temp_dir().join(format!("layr-img-sec-{}", process::id()));
        let _ = fs::remove_dir_all(&base);
        let (outside, stage, layer1, layer2) = (base.join("outside"), base.join("stage"), base.join("l1"), base.join("l2"));
        fs::create_dir_all(&outside).unwrap();
        fs::create_dir_all(&stage).unwrap();
        fs::create_dir_all(&layer1).unwrap();
        fs::create_dir_all(layer2.join("esc")).unwrap();
        // Layer 1 creates symlink `esc -> outside`, Layer 2 writes `esc/pwned`.
        std::os::unix::fs::symlink(&outside, layer1.join("esc")).unwrap();
        fs::write(layer2.join("esc/pwned"), b"nope").unwrap();
        copy_dir_merge(&layer1, &stage).unwrap();
        copy_dir_merge(&layer2, &stage).unwrap();
        assert!(!outside.join("pwned").exists(), "layer merge must replace symlink instead of writing outside stage");
        assert_eq!(fs::read(stage.join("esc/pwned")).unwrap(), b"nope");

        // Tar archive with `../escape` entry must be rejected.
        let tar_path = base.join("evil.tar");
        let mut tar_bytes = vec![0u8; 512];
        let bad_name = b"../escape.txt";
        tar_bytes[..bad_name.len()].copy_from_slice(bad_name);
        tar_bytes[124..136].copy_from_slice(b"00000000003\0");
        tar_bytes[156] = b'0';
        tar_bytes.extend_from_slice(b"pwn");
        tar_bytes.resize(512 + 512 + 1024, 0);
        fs::write(&tar_path, &tar_bytes).unwrap();
        assert!(extract_tar_layer_safe(&tar_path, &stage).is_err());
        let _ = fs::remove_dir_all(&base);
    }
}
