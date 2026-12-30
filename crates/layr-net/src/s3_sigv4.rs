//! Pure-Rust AWS Signature Version 4 (SigV4) S3 HTTP/2 client for `layr-net`.
//!
//! Eliminates per-object `aws s3 cp` / `aws s3api head-object` subprocess forks when syncing
//! large build caches (`target/`, `out/`, `node_modules/`) over `s3://` remotes. Resolves
//! credentials once from standard AWS environment variables (`AWS_ACCESS_KEY_ID`,
//! `AWS_SECRET_ACCESS_KEY`, optional `AWS_SESSION_TOKEN`) or a single
//! `aws configure export-credentials --format env-no-export` call (supporting IRSA, IMDS,
//! ECS, SSO, and named profiles), then multiplexes all HEAD/GET/PUT requests concurrently
//! over a single pooled HTTP/2 `MeteredHttpClient`.

use crate::http_client::{MeteredHttpClient, MeteredResponse};
use anyhow::{Result, bail};
use http::{Method, StatusCode};
use jiff::Timestamp;
use layr_objects::cost::{NetOp, net_op};
use layr_objects::fsutil::sha256_hex;
use sha2::{Digest, Sha256};
use std::sync::{Arc, RwLock};
use std::time::Duration;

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

impl SigV4S3Client {
    /// Attempt to construct a native SigV4 S3 client using ambient AWS credentials.
    /// Returns `None` if no AWS credentials can be resolved (callers fall back to `aws` CLI).
    pub fn try_from_env(bucket: &str, custom_endpoint: Option<&str>) -> Option<Self> {
        let creds = resolve_aws_credentials(custom_endpoint)?;
        let endpoint = custom_endpoint
            .map(str::to_string)
            .or_else(|| std::env::var("AWS_ENDPOINT_URL_S3").ok())
            .or_else(|| std::env::var("AWS_ENDPOINT_URL").ok())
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
            && let Some(actual) =
                resp.header("x-amz-bucket-region").map(|s| s.trim().to_string()).filter(|s| !s.is_empty() && *s != region)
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
        let mut hdrs: Vec<(String, String)> = vec![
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
        let signed_headers: String = hdrs.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>().join(";");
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
        let mut req_hdrs: Vec<(&str, &str)> = vec![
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
        let resp = self.send_signed(net_op::s3::HEAD, Method::HEAD, key, Vec::new(), &[]).await?;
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
        let resp = self.send_signed(net_op::s3::GET, Method::GET, key, Vec::new(), &[]).await?;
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
        Ok(Some((resp.bytes().await?, etag)))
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
                resp.text().await.unwrap_or_default().chars().take(200).collect::<String>()
            );
        }
        resp.drain_body().await;
        Ok(true)
    }
}

fn resolve_aws_credentials(custom_endpoint: Option<&str>) -> Option<AwsCredentials> {
    let env = |k| std::env::var(k).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    if let (Some(access_key_id), Some(secret_access_key)) = (env("AWS_ACCESS_KEY_ID"), env("AWS_SECRET_ACCESS_KEY")) {
        return Some(AwsCredentials { access_key_id, secret_access_key, session_token: env("AWS_SESSION_TOKEN") });
    }
    // Custom HTTP S3 endpoints without explicit AWS env/profile use bearer or unauthenticated HTTP;
    // avoid probing `aws configure export-credentials` (and ambient IMDS) on loopback/custom servers.
    if custom_endpoint.is_some() && env("AWS_PROFILE").is_none() {
        return None;
    }
    let out = crate::remote::run_aws_local(&["configure", "export-credentials", "--format", "env-no-export"], &[]).ok()?;
    if !out.status.success() {
        return None;
    }
    let (mut ak, mut sk, mut st) = (None, None, None);
    for (k, v) in String::from_utf8_lossy(&out.stdout).lines().filter_map(|l| l.split_once('=')) {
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
        .find_map(|k| std::env::var(k).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()))
        .or_else(|| {
            let o = crate::remote::run_aws_local(&["configure", "get", "region"], &[]).ok().filter(|o| o.status.success())?;
            let r = String::from_utf8_lossy(&o.stdout).trim().to_string();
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
    key.trim_start_matches('/').split('/').map(layr_objects::fsutil::percent_encode).collect::<Vec<_>>().join("/")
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
}
