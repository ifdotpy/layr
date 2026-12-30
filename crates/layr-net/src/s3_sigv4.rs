//! Pure-Rust AWS Signature Version 4 (SigV4) S3 HTTP/2 client for `layr-net`.
//!
//! Eliminates per-object `aws s3 cp` / `aws s3api head-object` subprocess forks when syncing
//! large build caches (`target/`, `out/`, `node_modules/`) over `s3://` remotes. Resolves
//! credentials once from standard AWS environment variables (`AWS_ACCESS_KEY_ID`,
//! `AWS_SECRET_ACCESS_KEY`, optional `AWS_SESSION_TOKEN`) or a single
//! `aws configure export-credentials --format env-no-export` call (supporting IRSA, IMDS,
//! ECS, SSO, and named profiles), then multiplexes all HEAD/GET/PUT requests concurrently
//! over a single pooled HTTP/2 `reqwest::Client`.

use anyhow::{Result, bail};
use jiff::Timestamp;
use sha2::{Digest, Sha256};
use std::process::Command;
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
    client: reqwest::Client,
}

impl SigV4S3Client {
    /// Attempt to construct a native SigV4 S3 client using ambient AWS credentials.
    /// Returns `None` if no AWS credentials can be resolved (callers fall back to `aws` CLI).
    pub fn try_from_env(bucket: &str, custom_endpoint: Option<&str>) -> Option<Self> {
        let creds = resolve_aws_credentials()?;
        let endpoint = custom_endpoint
            .map(str::to_string)
            .or_else(|| std::env::var("AWS_ENDPOINT_URL_S3").ok())
            .or_else(|| std::env::var("AWS_ENDPOINT_URL").ok())
            .filter(|s| !s.trim().is_empty());
        let client =
            crate::protocol::build_http_client_with_timeouts(Duration::from_secs(120), Some(Duration::from_secs(10))).ok()?;
        Some(Self {
            bucket: bucket.to_string(),
            region: Arc::new(RwLock::new(resolve_aws_region())),
            custom_endpoint: endpoint,
            creds,
            client,
        })
    }

    fn build_url_and_host(&self, key: &str, region: &str) -> (String, String, String) {
        let encoded_key = encode_s3_path(key);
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
            let canonical_uri = format!("/{}/{encoded_key}", self.bucket);
            (format!("{trimmed}{canonical_uri}"), host, canonical_uri)
        } else {
            let (host, canonical_uri) = (format!("{}.s3.{region}.amazonaws.com", self.bucket), format!("/{encoded_key}"));
            (format!("https://{host}{canonical_uri}"), host, canonical_uri)
        }
    }

    async fn send_signed(
        &self,
        method: reqwest::Method,
        key: &str,
        body: Vec<u8>,
        extra: &[(&str, &str)],
    ) -> Result<reqwest::Response> {
        let region = self.region.read().unwrap().clone();
        let resp = self.send_signed_once(method.clone(), key, &body, &region, extra).await?;
        // Auto-follow AWS S3 bucket region redirect header (`x-amz-bucket-region`) once
        if self.custom_endpoint.is_none()
            && matches!(
                resp.status(),
                reqwest::StatusCode::MOVED_PERMANENTLY
                    | reqwest::StatusCode::BAD_REQUEST
                    | reqwest::StatusCode::TEMPORARY_REDIRECT
            )
            && let Some(actual) = resp
                .headers()
                .get("x-amz-bucket-region")
                .and_then(|v| v.to_str().ok())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty() && *s != region)
        {
            *self.region.write().unwrap() = actual.clone();
            return self.send_signed_once(method, key, &body, &actual, extra).await;
        }
        Ok(resp)
    }

    async fn send_signed_once(
        &self,
        method: reqwest::Method,
        key: &str,
        body: &[u8],
        region: &str,
        extra: &[(&str, &str)],
    ) -> Result<reqwest::Response> {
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
        let mut req = self
            .client
            .request(method, &url)
            .header("x-amz-content-sha256", &payload_hash)
            .header("x-amz-date", &amz_date)
            .header("authorization", authorization);
        if let Some(ref tok) = self.creds.session_token {
            req = req.header("x-amz-security-token", tok);
        }
        for &(k, v) in extra {
            req = req.header(k, v);
        }
        if !body.is_empty() {
            req = req.header("content-type", "application/octet-stream").body(body.to_vec());
        }
        Ok(req.send().await?)
    }

    pub async fn head_object(&self, key: &str) -> Result<bool> {
        let resp = self.send_signed(reqwest::Method::HEAD, key, Vec::new(), &[]).await?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(false);
        }
        if resp.status().is_success() {
            return Ok(true);
        }
        bail!("S3 HEAD s3://{}/{} failed ({})", self.bucket, key, resp.status());
    }

    pub async fn get_object_with_etag(&self, key: &str) -> Result<Option<(Vec<u8>, Option<String>)>> {
        let resp = self.send_signed(reqwest::Method::GET, key, Vec::new(), &[]).await?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !resp.status().is_success() {
            bail!("S3 GET s3://{}/{} failed ({})", self.bucket, key, resp.status());
        }
        let etag = resp.headers().get(reqwest::header::ETAG).and_then(|v| v.to_str().ok()).map(str::to_string);
        Ok(Some((resp.bytes().await?.to_vec(), etag)))
    }

    /// Conditional S3 PUT: `Some(etag)` sends `If-Match`, `Some("*")` sends `If-None-Match: *`. Returns `false` on 412.
    pub async fn put_object_if_match(&self, key: &str, bytes: Vec<u8>, cond: Option<&str>) -> Result<bool> {
        let extra = match cond {
            Some("*") => &[("if-none-match", "*")][..],
            Some(e) => &[("if-match", e)][..],
            None => &[],
        };
        let resp = self.send_signed(reqwest::Method::PUT, key, bytes, extra).await?;
        if cond.is_some() && matches!(resp.status(), reqwest::StatusCode::PRECONDITION_FAILED | reqwest::StatusCode::CONFLICT) {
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
        Ok(true)
    }
}

fn resolve_aws_credentials() -> Option<AwsCredentials> {
    if let (Ok(ak), Ok(sk)) = (std::env::var("AWS_ACCESS_KEY_ID"), std::env::var("AWS_SECRET_ACCESS_KEY"))
        && !ak.trim().is_empty()
        && !sk.trim().is_empty()
    {
        return Some(AwsCredentials {
            access_key_id: ak.trim().to_string(),
            secret_access_key: sk.trim().to_string(),
            session_token: std::env::var("AWS_SESSION_TOKEN").ok().filter(|s| !s.trim().is_empty()),
        });
    }
    let out = Command::new("aws").args(["configure", "export-credentials", "--format", "env-no-export"]).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let (mut ak, mut sk, mut st) = (None, None, None);
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        if let Some(v) = line.strip_prefix("AWS_ACCESS_KEY_ID=") {
            ak = Some(v.trim().to_string());
        } else if let Some(v) = line.strip_prefix("AWS_SECRET_ACCESS_KEY=") {
            sk = Some(v.trim().to_string());
        } else if let Some(v) = line.strip_prefix("AWS_SESSION_TOKEN=").filter(|v| !v.trim().is_empty()) {
            st = Some(v.trim().to_string());
        }
    }
    Some(AwsCredentials { access_key_id: ak?, secret_access_key: sk?, session_token: st })
}

fn resolve_aws_region() -> String {
    for key in ["AWS_REGION", "AWS_DEFAULT_REGION"] {
        if let Ok(v) = std::env::var(key)
            && !v.trim().is_empty()
        {
            return v.trim().to_string();
        }
    }
    Command::new("aws")
        .args(["configure", "get", "region"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|r| !r.is_empty())
        .unwrap_or_else(|| "us-east-1".to_string())
}

fn sha256_hex(data: &[u8]) -> String {
    hex::encode(Sha256::digest(data))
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
