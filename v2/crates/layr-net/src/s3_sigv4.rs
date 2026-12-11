//! Pure-Rust AWS Signature Version 4 (SigV4) S3 HTTP/2 client for `layr-net`.
//!
//! Eliminates per-object `aws s3 cp` / `aws s3api head-object` subprocess forks when syncing
//! large build caches (`target/`, `out/`, `node_modules/`) over `s3://` remotes. Resolves
//! credentials once from standard AWS environment variables (`AWS_ACCESS_KEY_ID`,
//! `AWS_SECRET_ACCESS_KEY`, optional `AWS_SESSION_TOKEN`) or a single
//! `aws configure export-credentials --format env-no-export` call (supporting IRSA, IMDS,
//! ECS, SSO, and named profiles), then multiplexes all HEAD/GET/PUT requests concurrently
//! over a single pooled HTTP/2 `reqwest::Client`.

use anyhow::{bail, Result};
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
        let region = resolve_aws_region();
        let endpoint = custom_endpoint
            .map(str::to_string)
            .or_else(|| std::env::var("AWS_ENDPOINT_URL_S3").ok())
            .or_else(|| std::env::var("AWS_ENDPOINT_URL").ok())
            .filter(|s| !s.trim().is_empty());

        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(120))
            .pool_max_idle_per_host(64)
            .build()
            .ok()?;

        Some(Self {
            bucket: bucket.to_string(),
            region: Arc::new(RwLock::new(region)),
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
            let canonical_uri = format!("/{}/{}", self.bucket, encoded_key);
            let url = format!("{trimmed}{canonical_uri}");
            (url, host, canonical_uri)
        } else {
            let host = format!("{}.s3.{}.amazonaws.com", self.bucket, region);
            let canonical_uri = format!("/{encoded_key}");
            let url = format!("https://{host}{canonical_uri}");
            (url, host, canonical_uri)
        }
    }

    async fn send_signed(
        &self,
        method: reqwest::Method,
        key: &str,
        body: Vec<u8>,
    ) -> Result<reqwest::Response> {
        let region = self.region.read().unwrap().clone();
        let resp = self.send_signed_once(method.clone(), key, &body, &region).await?;
        // Auto-follow AWS S3 bucket region redirect header (`x-amz-bucket-region`) once
        if (resp.status() == reqwest::StatusCode::MOVED_PERMANENTLY
            || resp.status() == reqwest::StatusCode::BAD_REQUEST
            || resp.status() == reqwest::StatusCode::TEMPORARY_REDIRECT)
            && self.custom_endpoint.is_none()
        {
            if let Some(actual_region) = resp
                .headers()
                .get("x-amz-bucket-region")
                .and_then(|v| v.to_str().ok())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty() && *s != region)
            {
                *self.region.write().unwrap() = actual_region.clone();
                return self.send_signed_once(method, key, &body, &actual_region).await;
            }
        }
        Ok(resp)
    }

    async fn send_signed_once(
        &self,
        method: reqwest::Method,
        key: &str,
        body: &[u8],
        region: &str,
    ) -> Result<reqwest::Response> {
        let (url, host, canonical_uri) = self.build_url_and_host(key, region);
        let now = Timestamp::now();
        let amz_date = now.strftime("%Y%m%dT%H%M%SZ").to_string();
        let date_stamp = now.strftime("%Y%m%d").to_string();
        let payload_hash = sha256_hex(body);

        let mut canonical_headers = format!(
            "host:{host}\nx-amz-content-sha256:{payload_hash}\nx-amz-date:{amz_date}\n"
        );
        let mut signed_headers = "host;x-amz-content-sha256;x-amz-date".to_string();
        if let Some(ref tok) = self.creds.session_token {
            canonical_headers.push_str(&format!("x-amz-security-token:{tok}\n"));
            signed_headers.push_str(";x-amz-security-token");
        }

        let canonical_request = format!(
            "{}\n{}\n\n{}\n{}\n{}",
            method.as_str(),
            canonical_uri,
            canonical_headers,
            signed_headers,
            payload_hash
        );
        let scope = format!("{date_stamp}/{region}/s3/aws4_request");
        let string_to_sign = format!(
            "AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}",
            sha256_hex(canonical_request.as_bytes())
        );

        let k_date = hmac_sha256(
            format!("AWS4{}", self.creds.secret_access_key).as_bytes(),
            date_stamp.as_bytes(),
        );
        let k_region = hmac_sha256(&k_date, region.as_bytes());
        let k_service = hmac_sha256(&k_region, b"s3");
        let k_signing = hmac_sha256(&k_service, b"aws4_request");
        let signature = hex::encode(hmac_sha256(&k_signing, string_to_sign.as_bytes()));

        let authorization = format!(
            "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={signed_headers}, Signature={signature}",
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
        if !body.is_empty() {
            req = req
                .header("content-type", "application/octet-stream")
                .body(body.to_vec());
        }
        Ok(req.send().await?)
    }

    pub async fn head_object(&self, key: &str) -> Result<bool> {
        let resp = self.send_signed(reqwest::Method::HEAD, key, Vec::new()).await?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(false);
        }
        if resp.status().is_success() {
            return Ok(true);
        }
        bail!("S3 HEAD s3://{}/{} failed ({})", self.bucket, key, resp.status());
    }

    pub async fn get_object(&self, key: &str) -> Result<Option<Vec<u8>>> {
        let resp = self.send_signed(reqwest::Method::GET, key, Vec::new()).await?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !resp.status().is_success() {
            bail!("S3 GET s3://{}/{} failed ({})", self.bucket, key, resp.status());
        }
        Ok(Some(resp.bytes().await?.to_vec()))
    }

    pub async fn put_object(&self, key: &str, bytes: Vec<u8>) -> Result<()> {
        let resp = self.send_signed(reqwest::Method::PUT, key, bytes).await?;
        if !resp.status().is_success() {
            let status = resp.status();
            let msg = resp.text().await.unwrap_or_default();
            bail!(
                "S3 PUT s3://{}/{} failed ({}): {}",
                self.bucket,
                key,
                status,
                msg.chars().take(200).collect::<String>()
            );
        }
        Ok(())
    }
}

fn resolve_aws_credentials() -> Option<AwsCredentials> {
    if let (Ok(ak), Ok(sk)) = (
        std::env::var("AWS_ACCESS_KEY_ID"),
        std::env::var("AWS_SECRET_ACCESS_KEY"),
    ) {
        if !ak.trim().is_empty() && !sk.trim().is_empty() {
            let st = std::env::var("AWS_SESSION_TOKEN")
                .ok()
                .filter(|s| !s.trim().is_empty());
            return Some(AwsCredentials {
                access_key_id: ak.trim().to_string(),
                secret_access_key: sk.trim().to_string(),
                session_token: st,
            });
        }
    }

    // One-shot credential export via AWS CLI v2 (works with IRSA, IMDS, ECS, SSO, profiles)
    let out = Command::new("aws")
        .args(["configure", "export-credentials", "--format", "env-no-export"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut ak = None;
    let mut sk = None;
    let mut st = None;
    for line in text.lines() {
        if let Some(v) = line.strip_prefix("AWS_ACCESS_KEY_ID=") {
            ak = Some(v.trim().to_string());
        } else if let Some(v) = line.strip_prefix("AWS_SECRET_ACCESS_KEY=") {
            sk = Some(v.trim().to_string());
        } else if let Some(v) = line.strip_prefix("AWS_SESSION_TOKEN=") {
            if !v.trim().is_empty() {
                st = Some(v.trim().to_string());
            }
        }
    }
    Some(AwsCredentials {
        access_key_id: ak?,
        secret_access_key: sk?,
        session_token: st,
    })
}

fn resolve_aws_region() -> String {
    for key in ["AWS_REGION", "AWS_DEFAULT_REGION"] {
        if let Ok(v) = std::env::var(key) {
            if !v.trim().is_empty() {
                return v.trim().to_string();
            }
        }
    }
    if let Ok(out) = Command::new("aws").args(["configure", "get", "region"]).output() {
        if out.status.success() {
            let r = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !r.is_empty() {
                return r;
            }
        }
    }
    "us-east-1".to_string()
}

fn sha256_hex(data: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(data);
    hex::encode(h.finalize())
}

/// Pure-Rust RFC 2104 HMAC-SHA256 using `sha2::Sha256` (zero extra crate dependencies).
pub(crate) fn hmac_sha256(key: &[u8], msg: &[u8]) -> [u8; 32] {
    const BLOCK: usize = 64;
    let mut k = [0u8; BLOCK];
    if key.len() > BLOCK {
        let hashed = Sha256::digest(key);
        k[..32].copy_from_slice(&hashed);
    } else {
        k[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0x36u8; BLOCK];
    let mut opad = [0x5cu8; BLOCK];
    for i in 0..BLOCK {
        ipad[i] ^= k[i];
        opad[i] ^= k[i];
    }
    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(msg);
    let inner_hash = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_hash);
    let out = outer.finalize();
    let mut res = [0u8; 32];
    res.copy_from_slice(&out);
    res
}

fn encode_s3_path(key: &str) -> String {
    let mut out = String::with_capacity(key.len());
    for b in key.trim_start_matches('/').bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~' | b'/') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hmac_sha256_matches_rfc4231_test_vector_1() {
        let key = [0x0bu8; 20];
        let data = b"Hi There";
        let mac = hmac_sha256(&key, data);
        assert_eq!(
            hex::encode(mac),
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
        );
    }
}
