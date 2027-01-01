//! Pure-Rust AWS Signature Version 4 (SigV4) S3 HTTP/2 client for `layr-net`.
//!
//! Eliminates per-object `aws s3 cp` / `aws s3api head-object` subprocess forks when syncing
//! large build caches (`target/`, `out/`, `node_modules/`) over `s3://` remotes. Resolves
//! credentials once from standard AWS environment variables (`AWS_ACCESS_KEY_ID`,
//! `AWS_SECRET_ACCESS_KEY`, optional `AWS_SESSION_TOKEN`) or a single
//! `aws configure export-credentials --format env-no-export` call (supporting IRSA, IMDS,
//! ECS, SSO, and named profiles), then multiplexes all HEAD/GET/PUT requests concurrently
//! over a single pooled HTTP/2 `MeteredHttpClient`.

use crate::{
    http_client::{MeteredHttpClient, MeteredResponse},
    negotiate,
    protocol::{ProjectMetaSnapshot, merge_change_record, sanitize_wire_change},
    remote::{AwsLocalConfig, max_signed_epoch, run_aws_local},
};
use anyhow::{Result, bail};
use http::{Method, StatusCode};
use jiff::Timestamp;
use layr_cache::raw_toolchain;
use layr_core::{git::validate_git_ref_name, layer::strictly_widens_paths, now_unix, short_oid};
use layr_objects::fsutil::lossy;
use layr_objects::{
    GitOid, ObjectPool, WrappedLayerKey,
    cost::{NetOp, net_op},
    fsutil::{percent_encode, sha256_hex},
};
use sha2::{Digest, Sha256};
use std::{
    env,
    sync::{Arc, RwLock},
    time::Duration,
};

#[derive(Clone, Debug)]
pub struct AwsCredentials {
    pub access_key_id: String,
    pub secret_access_key: String,
    pub session_token: Option<String>,
}

#[derive(Clone, Debug)]
pub struct SigV4S3Client {
    bucket: String,
    region: Arc<RwLock<String>>,
    custom_endpoint: Option<String>,
    creds: AwsCredentials,
    client: MeteredHttpClient,
}

fn is_valid_aws_region(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 32
        && s.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && s.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric)
        && s.as_bytes().last().is_some_and(u8::is_ascii_alphanumeric)
}

impl SigV4S3Client {
    /// Attempt to construct a native SigV4 S3 client using ambient AWS credentials.
    /// Returns `None` if no AWS credentials can be resolved (callers fall back to `aws` CLI).
    pub fn try_from_env(bucket: &str, custom_endpoint: Option<&str>) -> Option<Self> {
        let creds = resolve_aws_credentials(custom_endpoint)?;
        let endpoint = custom_endpoint
            .map(str::to_string)
            .or_else(|| env::var("AWS_ENDPOINT_URL_S3").ok())
            .or_else(|| env::var("AWS_ENDPOINT_URL").ok())
            .filter(|s| !s.trim().is_empty());
        let client = MeteredHttpClient::new(Duration::from_secs(120), Some(Duration::from_secs(10))).ok()?;
        Some(Self {
            bucket: bucket.to_string(),
            region: Arc::new(RwLock::new(resolve_aws_region())),
            custom_endpoint: endpoint,
            creds,
            client,
        })
    }

    fn build_url_and_host(&self, key: &str, region: &str) -> (String, String, String) {
        let enc = encode_s3_path(key);
        if let Some(ref ep) = self.custom_endpoint {
            let trimmed = ep.trim_end_matches('/');
            let host = trimmed
                .strip_prefix("https://")
                .or_else(|| trimmed.strip_prefix("http://"))
                .unwrap_or(trimmed)
                .split('/')
                .next()
                .unwrap_or("")
                .to_string();
            let uri = format!("/{}/{enc}", self.bucket);
            (format!("{trimmed}{uri}"), host, uri)
        } else {
            let (host, uri) = (format!("{}.s3.{region}.amazonaws.com", self.bucket), format!("/{enc}"));
            (format!("https://{host}{uri}"), host, uri)
        }
    }

    async fn send_signed(
        &self,
        op: NetOp,
        method: Method,
        key: &str,
        body: Vec<u8>,
        extra: &[(&str, &str)],
    ) -> Result<MeteredResponse> {
        let region = self.region.read().unwrap().clone();
        let resp = self.send_signed_once(op, method.clone(), key, &body, &region, extra).await?;
        // Auto-follow AWS S3 bucket region redirect header (`x-amz-bucket-region`) once
        if self.custom_endpoint.is_none()
            && matches!(resp.status(), StatusCode::MOVED_PERMANENTLY | StatusCode::BAD_REQUEST | StatusCode::TEMPORARY_REDIRECT)
            && let Some(actual) = resp
                .header("x-amz-bucket-region")
                .map(|s| s.trim().to_string())
                .filter(|s| *s != region && is_valid_aws_region(s))
        {
            *self.region.write().unwrap() = actual.clone();
            return self.send_signed_once(op, method, key, &body, &actual, extra).await;
        }
        Ok(resp)
    }

    async fn send_signed_once(
        &self,
        op: NetOp,
        method: Method,
        key: &str,
        body: &[u8],
        region: &str,
        extra: &[(&str, &str)],
    ) -> Result<MeteredResponse> {
        let (url, host, canonical_uri) = self.build_url_and_host(key, region);
        let now = Timestamp::now();
        let (amz_date, date_stamp, payload_hash) =
            (now.strftime("%Y%m%dT%H%M%SZ").to_string(), now.strftime("%Y%m%d").to_string(), sha256_hex(body));
        let mut hdrs: Vec<_> = vec![
            ("host".into(), host),
            ("x-amz-content-sha256".into(), payload_hash.clone()),
            ("x-amz-date".into(), amz_date.clone()),
        ];
        if let Some(ref tok) = self.creds.session_token {
            hdrs.push(("x-amz-security-token".into(), tok.clone()));
        }
        for &(k, v) in extra {
            hdrs.push((k.to_ascii_lowercase(), v.trim().to_string()));
        }
        hdrs.sort_by(|a, b| a.0.cmp(&b.0));
        let canonical_headers: String = hdrs.iter().map(|(k, v)| format!("{k}:{v}\n")).collect();
        let signed_headers = hdrs.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>().join(";");
        let canonical_request =
            format!("{}\n{canonical_uri}\n\n{canonical_headers}\n{signed_headers}\n{payload_hash}", method.as_str());
        let scope = format!("{date_stamp}/{region}/s3/aws4_request");
        let string_to_sign = format!("AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}", sha256_hex(canonical_request.as_bytes()));
        let k_date = hmac_sha256(format!("AWS4{}", self.creds.secret_access_key).as_bytes(), date_stamp.as_bytes());
        let k_signing = hmac_sha256(&hmac_sha256(&hmac_sha256(&k_date, region.as_bytes()), b"s3"), b"aws4_request");
        let sig = hex::encode(hmac_sha256(&k_signing, string_to_sign.as_bytes()));
        let authorization = format!(
            "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={signed_headers}, Signature={sig}",
            self.creds.access_key_id
        );
        let mut req_hdrs = vec![
            ("x-amz-content-sha256", payload_hash.as_str()),
            ("x-amz-date", amz_date.as_str()),
            ("authorization", authorization.as_str()),
        ];
        if let Some(ref tok) = self.creds.session_token {
            req_hdrs.push(("x-amz-security-token", tok.as_str()));
        }
        req_hdrs.extend_from_slice(extra);
        if !body.is_empty() {
            req_hdrs.push(("content-type", "application/octet-stream"));
        }
        self.client.send(op, method, &url, &req_hdrs, body.to_vec()).await
    }

    pub async fn head_object(&self, key: &str) -> Result<bool> {
        let resp = self.send_signed(net_op::s3::HEAD, Method::HEAD, key, vec![], &[]).await?;
        let status = resp.status();
        resp.drain_body().await;
        if status == StatusCode::NOT_FOUND {
            return Ok(false);
        }
        if status.is_success() {
            return Ok(true);
        }
        bail!("S3 HEAD s3://{}/{} failed ({status})", self.bucket, key);
    }

    pub async fn get_object_with_etag(&self, key: &str) -> Result<Option<(Vec<u8>, Option<String>)>> {
        let resp = self.send_signed(net_op::s3::GET, Method::GET, key, vec![], &[]).await?;
        if resp.status() == StatusCode::NOT_FOUND {
            resp.drain_body().await;
            return Ok(None);
        }
        if !resp.status().is_success() {
            let status = resp.status();
            resp.drain_body().await;
            bail!("S3 GET s3://{}/{} failed ({status})", self.bucket, key);
        }
        let etag = resp.header("etag").map(str::to_string);
        Ok(Some((resp.bytes_bounded(crate::wire::MAX_SINGLE_GIT_BODY_BYTES).await?, etag)))
    }

    /// Conditional S3 PUT: `Some(etag)` sends `If-Match`, `Some("*")` sends `If-None-Match: *`. Returns `false` on 412.
    pub async fn put_object_if_match(&self, key: &str, bytes: Vec<u8>, cond: Option<&str>) -> Result<bool> {
        let extra = match cond {
            Some("*") => &[("if-none-match", "*")][..],
            Some(e) => &[("if-match", e)][..],
            None => &[],
        };
        let resp = self.send_signed(net_op::s3::PUT, Method::PUT, key, bytes, extra).await?;
        if cond.is_some() && matches!(resp.status(), StatusCode::PRECONDITION_FAILED | StatusCode::CONFLICT) {
            resp.drain_body().await;
            return Ok(false);
        }
        if !resp.status().is_success() {
            let status = resp.status();
            bail!(
                "S3 PUT s3://{}/{} failed ({status}): {}",
                self.bucket,
                key,
                resp.text_bounded(64 * 1024).await.unwrap_or_default().chars().take(200).collect::<String>()
            );
        }
        resp.drain_body().await;
        Ok(true)
    }
}

fn resolve_aws_credentials(custom_endpoint: Option<&str>) -> Option<AwsCredentials> {
    let env = |k| env::var(k).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    if let (Some(access_key_id), Some(secret_access_key)) = (env("AWS_ACCESS_KEY_ID"), env("AWS_SECRET_ACCESS_KEY")) {
        return Some(AwsCredentials { access_key_id, secret_access_key, session_token: env("AWS_SESSION_TOKEN") });
    }
    // Custom HTTP S3 endpoints without explicit AWS env/profile use bearer or unauthenticated HTTP;
    // avoid probing `aws configure export-credentials` (and ambient IMDS) on loopback/custom servers.
    if custom_endpoint.is_some() && env("AWS_PROFILE").is_none() {
        return None;
    }
    let out = run_aws_local(AwsLocalConfig::ExportCredentials).ok()?;
    if !out.status.success() {
        return None;
    }
    let (mut ak, mut sk, mut st) = (None, None, None);
    for (k, v) in lossy(&out.stdout).lines().filter_map(|l| l.split_once('=')) {
        let v = v.trim();
        if v.is_empty() {
            continue;
        }
        match k {
            "AWS_ACCESS_KEY_ID" => ak = Some(v.to_string()),
            "AWS_SECRET_ACCESS_KEY" => sk = Some(v.to_string()),
            "AWS_SESSION_TOKEN" => st = Some(v.to_string()),
            _ => {}
        }
    }
    Some(AwsCredentials { access_key_id: ak?, secret_access_key: sk?, session_token: st })
}

fn resolve_aws_region() -> String {
    ["AWS_REGION", "AWS_DEFAULT_REGION"]
        .into_iter()
        .find_map(|k| env::var(k).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()))
        .or_else(|| {
            let o = run_aws_local(AwsLocalConfig::GetRegion).ok().filter(|o| o.status.success())?;
            let r = lossy(&o.stdout).trim().to_string();
            (!r.is_empty()).then_some(r)
        })
        .unwrap_or_else(|| "us-east-1".into())
}

/// Pure-Rust RFC 2104 HMAC-SHA256 using `sha2::Sha256` (zero extra crate dependencies).
pub(crate) fn hmac_sha256(key: &[u8], msg: &[u8]) -> [u8; 32] {
    const BLOCK: usize = 64;
    let mut k = [0u8; BLOCK];
    if key.len() > BLOCK {
        k[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        k[..key.len()].copy_from_slice(key);
    }
    let (mut ipad, mut opad) = ([0x36u8; BLOCK], [0x5cu8; BLOCK]);
    for i in 0..BLOCK {
        ipad[i] ^= k[i];
        opad[i] ^= k[i];
    }
    let inner = Sha256::new().chain_update(ipad).chain_update(msg).finalize();
    Sha256::new().chain_update(opad).chain_update(inner).finalize().into()
}

fn encode_s3_path(key: &str) -> String {
    key.trim_start_matches('/').split('/').map(percent_encode).collect::<Vec<_>>().join("/")
}

#[cfg(test)]
pub(crate) fn merge_meta_snapshots(base: ProjectMetaSnapshot, incoming: &ProjectMetaSnapshot) -> ProjectMetaSnapshot {
    merge_meta_snapshots_checked(base, incoming, &std::collections::BTreeMap::new()).0
}

pub(crate) fn merge_meta_snapshots_checked(
    mut base: ProjectMetaSnapshot,
    incoming: &ProjectMetaSnapshot,
    synced_refs: &std::collections::BTreeMap<String, String>,
) -> (ProjectMetaSnapshot, Vec<String>) {
    use crate::negotiate;
    use std::collections::HashSet;
    for inc in &incoming.layers {
        if let Some(ex) = base.layers.iter_mut().find(|l| l.name == inc.name) {
            let (ex_has_signed, inc_has_signed) =
                (ex.wrapped_keys.iter().any(WrappedLayerKey::is_signed), inc.wrapped_keys.iter().any(WrappedLayerKey::is_signed));
            let (ex_epoch, inc_epoch) = (max_signed_epoch(ex), max_signed_epoch(inc));
            if inc_epoch > ex_epoch && inc.key_id.is_some() {
                ex.key_id = inc.key_id.clone();
                ex.wrapped_keys = inc.wrapped_keys.clone();
                if !inc.paths.is_empty() {
                    ex.paths = inc.paths.clone();
                }
            } else if inc_epoch == ex_epoch {
                if (!ex_has_signed && inc_has_signed && inc.key_id.is_some()) || ex.key_id.is_none() {
                    ex.key_id = inc.key_id.clone();
                }
                let kid_compat = !ex_has_signed || ex.key_id.is_none() || inc.key_id == ex.key_id;
                if kid_compat {
                    for wk in &inc.wrapped_keys {
                        let keep = ex.wrapped_keys.iter().find(|x| x.peer_id == wk.peer_id).is_some_and(|ew| {
                            !wk.is_signed()
                                || (ew.is_signed()
                                    && (ew.key_epoch > wk.key_epoch
                                        || (ew.key_epoch == wk.key_epoch
                                            && match (&ew.signed_paths, &wk.signed_paths) {
                                                (Some(ep), Some(wp)) => strictly_widens_paths(ep, wp),
                                                _ => false,
                                            })))
                        });
                        if !keep {
                            ex.wrapped_keys.retain(|x| x.peer_id != wk.peer_id);
                            ex.wrapped_keys.push(wk.clone());
                        }
                    }
                }
                let inc_signs_paths = (!ex_has_signed && !inc_has_signed)
                    || (kid_compat
                        && inc
                            .wrapped_keys
                            .iter()
                            .any(|w| w.is_signed() && w.signed_paths.as_deref() == Some(inc.paths.as_slice())));
                if (ex.paths.is_empty() || inc_signs_paths) && strictly_widens_paths(&inc.paths, &ex.paths) {
                    ex.paths = inc.paths.clone();
                }
            }
            if inc.remote_url.is_some() {
                ex.remote_url = inc.remote_url.clone();
            }
        } else {
            base.layers.push(inc.clone());
        }
    }
    if base.git_hash_algo.is_none() {
        base.git_hash_algo = incoming.git_hash_algo.clone();
    }
    let mut commit_oids: HashSet<_> = base.commits.iter().map(|c| c.oid.clone()).collect();
    for c in &incoming.commits {
        if commit_oids.insert(c.oid.clone()) {
            base.commits.push(c.clone());
        }
    }
    // Refs: fast-forward, preserve newer remote heads, allow intentional local rewrites when
    // the remote tip matches this device's last synced tip, and refuse unmerged divergence.
    let mut refused = vec![];
    for r in &incoming.refs {
        if let Some(ex) = base.refs.iter_mut().find(|x| x.layer == r.layer && x.name == r.name) {
            if ex.target_oid == r.target_oid {
                continue;
            }
            if ex.immutable {
                refused.push(format!("{} (immutable)", r.name));
                continue;
            }
            let ex_anc = negotiate::commit_ancestry(&base.commits, &HashSet::from([ex.target_oid.as_str()]));
            if ex_anc.contains(r.target_oid.as_str()) {
                continue;
            }
            let inc_anc = negotiate::commit_ancestry(&base.commits, &HashSet::from([r.target_oid.as_str()]));
            let local_rewrite =
                synced_refs.get(&negotiate::ref_key(&r.layer, &r.name)).map(String::as_str) == Some(ex.target_oid.as_str());
            if inc_anc.contains(ex.target_oid.as_str()) || local_rewrite {
                *ex = r.clone();
            } else {
                refused.push(format!(
                    "{} diverged (remote {}, local {})",
                    r.name,
                    short_oid(&ex.target_oid),
                    short_oid(&r.target_oid)
                ));
            }
        } else {
            base.refs.push(r.clone());
        }
    }
    for ce in &incoming.cache_entries {
        let raw = raw_toolchain(&ce.toolchain);
        let same = |x: &crate::protocol::CacheEntryRecord| {
            x.commit_oid == ce.commit_oid
                && x.cache_name == ce.cache_name
                && x.os == ce.os
                && x.arch == ce.arch
                && raw_toolchain(&x.toolchain) == raw
        };
        if base.cache_entries.iter().any(|x| same(x) && (x.created_at, x.toolchain == raw) > (ce.created_at, ce.toolchain == raw))
        {
            continue;
        }
        base.cache_entries.retain(|x| !same(x));
        base.cache_entries.push(ce.clone());
    }
    for ac in &incoming.action_cache {
        if let Some(ex) = base.action_cache.iter_mut().find(|x| x.key == ac.key) {
            if ac.last_used_at >= ex.last_used_at {
                *ex = ac.clone();
            }
        } else {
            base.action_cache.push(ac.clone());
        }
    }
    let now_s = now_unix();
    for ch in &incoming.changes {
        if validate_git_ref_name(&ch.target_ref).is_err() {
            continue;
        }
        let inc = sanitize_wire_change(ch.clone(), now_s);
        if let Some(ex) = base.changes.iter_mut().find(|x| x.id == inc.id) {
            let cur = sanitize_wire_change(ex.clone(), now_s);
            *ex = merge_change_record(&cur, &inc);
        } else {
            base.changes.push(inc);
        }
    }
    let mut att_ids: HashSet<_> = base.attachments.iter().map(|a| a.id.clone()).collect();
    for a in &incoming.attachments {
        if att_ids.insert(a.id.clone()) {
            base.attachments.push(a.clone());
        }
    }
    (base, refused)
}

/// Trim `meta.cache_entries` to at most `max_keep` newest entries per `(cache_name, os, arch,
/// toolchain)` and drop commits that are no longer referenced by any ref or retained cache entry.
pub(crate) fn prune_meta_snapshot_caches(meta: &mut ProjectMetaSnapshot, max_keep: usize, pool: Option<&ObjectPool>) {
    use std::collections::{BTreeMap, HashSet};
    if max_keep == 0 {
        return;
    }
    let mut groups: BTreeMap<(String, String, String, String), Vec<crate::protocol::CacheEntryRecord>> = BTreeMap::new();
    for ce in meta.cache_entries.drain(..) {
        let key = (ce.cache_name.clone(), ce.os.clone(), ce.arch.clone(), raw_toolchain(&ce.toolchain).to_owned());
        groups.entry(key).or_default().push(ce);
    }
    let mut kept_entries = vec![];
    for (_key, mut entries) in groups {
        entries.sort_by(|a, b| b.created_at.cmp(&a.created_at).then_with(|| b.commit_oid.cmp(&a.commit_oid)));
        entries.truncate(max_keep);
        kept_entries.extend(entries);
    }
    let known_commits: HashSet<&str> = meta.commits.iter().map(|c| c.oid.as_str()).collect();
    let mut dag_roots: HashSet<String> = meta.refs.iter().map(|r| r.target_oid.clone()).collect();
    for ch in &meta.changes {
        dag_roots.extend(
            [Some(&ch.head_oid), ch.source_head_oid.as_ref(), ch.expected_target_oid.as_ref()].into_iter().flatten().cloned(),
        );
    }
    let mut uncertain = false;
    for r in meta.refs.iter().filter(|r| !known_commits.contains(r.target_oid.as_str())) {
        match pool.and_then(|p| {
            GitOid::from_hex(&r.target_oid).ok().and_then(|go| p.peel_git_tag_chain(&go, false, false).ok().flatten())
        }) {
            Some((_, target, _)) => {
                dag_roots.insert(target.to_hex());
            }
            None => uncertain = true,
        }
    }
    let root_refs: HashSet<&str> = dag_roots.iter().map(String::as_str).collect();
    let mut keep_oids: HashSet<String> =
        negotiate::commit_ancestry(&meta.commits, &root_refs).into_iter().map(str::to_owned).collect();
    keep_oids.extend(dag_roots);
    keep_oids.extend(kept_entries.iter().map(|ce| ce.commit_oid.clone()));
    let enc_layers: HashSet<_> = meta.layers.iter().filter(|l| l.visibility.is_encrypted()).map(|l| l.name.clone()).collect();
    meta.cache_entries = kept_entries;
    if !uncertain {
        meta.commits.retain(|c| keep_oids.contains(&c.oid) || enc_layers.contains(&c.layer));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hmac_sha256_matches_rfc4231_test_vector_1() {
        let key = [0x0bu8; 20];
        let data = b"Hi There";
        let mac = hmac_sha256(&key, data);
        assert_eq!(hex::encode(mac), "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7");
    }

    #[test]
    fn aws_region_redirect_validation_rejects_malformed_values() {
        assert!(is_valid_aws_region("us-east-1"));
        assert!(is_valid_aws_region("eu-central-2"));
        for bad in ["", "-us-east-1", "us-east-1-", "US-EAST-1", "us-east-1.evil.com", "us/east", "us east", &"a".repeat(33)] {
            assert!(!is_valid_aws_region(bad), "must reject '{bad}'");
        }
    }
}
