use super::aws::{self, Credentials, EMPTY_SHA256};
#[derive(Clone, Debug)]
pub struct Object {
    pub key: String,
    pub modified: i64,
    /// The stored bytes, when the listing says.
    pub size: Option<u64>,
}

use anyhow::{anyhow, bail, Context, Result};
use layr_hashers::{ContentAddress, Digest};
use reqwest::blocking::Client;
use reqwest::Method;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// The time limit of a call without a body, and the base of one with a body.
const LIMIT: Duration = Duration::from_secs(120);
/// The slowest transfer that a sized put or get chunk waits for, in bytes a second.
const SLOWEST: u64 = 100_000;
/// Switch to S3 multipart before the single-request limit of 5 GB.
const MULTIPART_THRESHOLD: usize = 256 << 20;
/// S3 permits at most 10,000 upload parts, each at most 5 GiB.
const S3_MAX_PARTS: usize = 10_000;
const S3_MAX_PART_BYTES: usize = 5 * 1024 * 1024 * 1024;
const S3_PART_BYTES: usize = 64 << 20;
/// Download larger or unsized objects in bounded Range chunks so slow links never hit
/// a single-request timeout and transient failures retry only the affected chunk.
const GET_CHUNK_BYTES: u64 = 16 << 20;
const GET_ATTEMPTS: u32 = 4;
const GET_RETRY_BASE: Duration = Duration::from_secs(1);

struct Reply {
    status: u16,
    headers: reqwest::header::HeaderMap,
    body: Vec<u8>,
}

fn xml_escape(value: &str) -> String {
    value.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&apos;")
}

#[derive(Clone)]
pub struct S3 {
    http: Client,
    credentials: Credentials,
    profile: Option<aws::profile::Profile>,
    // Shared by clones, so one refresh serves every copy of the client.
    refreshed: std::sync::Arc<std::sync::Mutex<Option<(Credentials, std::time::Instant)>>>,
    bucket: String,
    region: String,
    endpoint: Option<String>,
    prefix: String,
}

impl S3 {
    /// `endpoint` (`http://127.0.0.1:9000`) replaces AWS with a path-style test store.
    pub fn new(bucket: &str, region: &str, credentials: Credentials, endpoint: Option<&str>) -> Result<Self> {
        let http = Client::builder()
            .user_agent("layr")
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(30))
            .tcp_keepalive(Duration::from_secs(60))
            .build()?;
        Self::new_with_client(bucket, region, credentials, endpoint, http)
    }

    /// Use a caller-owned client with its connection policy and time limits.
    pub fn new_with_client(
        bucket: &str,
        region: &str,
        credentials: Credentials,
        endpoint: Option<&str>,
        http: Client,
    ) -> Result<Self> {
        Ok(S3 {
            http,
            credentials,
            profile: None,
            refreshed: std::sync::Arc::new(std::sync::Mutex::new(None)),
            bucket: bucket.to_string(),
            region: region.to_string(),
            endpoint: endpoint.map(str::to_string),
            prefix: String::new(),
        })
    }

    /// Return a signed response without consuming its body. The caller must bound reads.
    pub fn request(
        &self,
        method: Method,
        key: &str,
        query: &[(&str, &str)],
        headers: &[(&str, &str)],
        body: Vec<u8>,
        limit: Duration,
    ) -> Result<reqwest::blocking::Response> {
        let payload = if body.is_empty() { EMPTY_SHA256.to_string() } else { hex::encode(ContentAddress::digest(&body)) };
        self.request_body(method, key, query, headers, body.into(), &payload, limit)
    }

    fn request_body(
        &self,
        method: Method,
        key: &str,
        query: &[(&str, &str)],
        headers: &[(&str, &str)],
        body: reqwest::blocking::Body,
        payload: &str,
        limit: Duration,
    ) -> Result<reqwest::blocking::Response> {
        let credentials = if let Some(profile) = &self.profile {
            let mut cached = self.refreshed.lock().unwrap();
            if cached.as_ref().is_none_or(|(_, at)| at.elapsed() >= Duration::from_secs(300)) {
                *cached = Some((profile.credentials(&self.http)?, std::time::Instant::now()));
            }
            cached.as_ref().unwrap().0.clone()
        } else {
            self.credentials.clone()
        };
        if credentials.key_id.is_empty() || credentials.secret.is_empty() {
            bail!("set AWS_ACCESS_KEY_ID and AWS_SECRET_ACCESS_KEY");
        }
        let (base, path) = aws::s3_location(&self.bucket, &self.region, self.endpoint.as_deref(), key);
        let url = reqwest::Url::parse(&base).map_err(|_| anyhow!("invalid S3 endpoint"))?;
        // The Host header that reqwest sends: the port only when it is not the default one.
        let host = match (url.host_str(), url.port()) {
            (Some(h), Some(p)) => format!("{h}:{p}"),
            (Some(h), None) => h.to_string(),
            _ => bail!("S3 endpoint has no host"),
        };
        let unix = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
        let signed = aws::sign(
            &aws::Request { method: method.as_str(), host: &host, path: &path, query, headers, payload_sha256: payload },
            &credentials,
            &self.region,
            "s3",
            unix,
        );
        let mut target = format!("{base}{}", aws::uri_encode(&path, true));
        if !query.is_empty() {
            target = format!("{target}?{}", aws::query_string(query));
        }
        // A time limit for the whole call: reqwest's read timeout would end an upload that
        // takes longer than the limit, however steadily it goes.
        let has_body = method == Method::PUT || method == Method::POST;
        let mut request = self.http.request(method, target).timeout(limit);
        for (name, value) in headers.iter().copied() {
            request = request.header(name, value);
        }
        for (name, value) in &signed {
            request = request.header(name, value);
        }
        if has_body {
            request = request.body(body);
        }
        request.send().map_err(reqwest::Error::without_url).map_err(Into::into)
    }

    /// Stream a create-once object from a seekable, bounded local ciphertext spool.
    pub fn put_file_new(&self, key: &str, mut file: std::fs::File) -> Result<bool> {
        use std::io::{Read, Seek, SeekFrom};
        let length = file.metadata()?.len();
        let mut digest = ContentAddress::new();
        let mut buffer = [0u8; 65536];
        loop {
            let n = file.read(&mut buffer)?;
            if n == 0 {
                break;
            }
            digest.update(&buffer[..n]);
        }
        file.seek(SeekFrom::Start(0))?;
        let response = self.request_body(
            Method::PUT,
            &self.key(key),
            &[],
            &[("if-none-match", "*")],
            reqwest::blocking::Body::sized(file, length),
            &hex::encode(digest.finalize()),
            LIMIT + Duration::from_secs(length / SLOWEST),
        )?;
        match response.status().as_u16() {
            200 | 201 | 204 => Ok(true),
            409 | 412 => Ok(false),
            status => bail!("S3 put: HTTP {status}"),
        }
    }

    /// Create once with one 8 MiB multipart part in memory. Any read, size or S3
    /// failure aborts the upload, including a caller disconnect reported by `input`.
    pub fn put_stream_new(&self, key: &str, input: &mut dyn std::io::Read, expected: u64, maximum: u64) -> Result<bool> {
        use std::io::Read;
        if expected > maximum {
            bail!("stream exceeds object limit");
        }
        let key = self.key(key);
        let mut response = self.request(Method::POST, &key, &[("uploads", "")], &[], Vec::new(), LIMIT)?;
        let status = response.status().as_u16();
        let mut xml = String::new();
        response.by_ref().take(65537).read_to_string(&mut xml)?;
        if status != 200 || xml.len() > 65536 {
            bail!("S3 create multipart: HTTP {status}");
        }
        let id = aws::xml_text(&xml, "UploadId").filter(|s| !s.is_empty()).context("S3 omitted upload ID")?;
        let result = (|| -> Result<bool> {
            let mut total = 0u64;
            let mut complete = String::from("<CompleteMultipartUpload>");
            for number in 1..=S3_MAX_PARTS {
                // Never retain a previous part while allocating the next one.
                let mut part = vec![0u8; 8 << 20];
                let mut used = 0;
                while used < part.len() {
                    let n = input.read(&mut part[used..])?;
                    if n == 0 {
                        break;
                    }
                    used += n;
                    total += n as u64;
                    if total > maximum || total > expected {
                        bail!("stream exceeds object limit or Content-Length");
                    }
                }
                part.truncate(used);
                if used == 0 && number > 1 {
                    break;
                }
                let number = number.to_string();
                let response =
                    self.request(Method::PUT, &key, &[("partNumber", &number), ("uploadId", &id)], &[], part, LIMIT)?;
                if response.status().as_u16() != 200 {
                    bail!("S3 upload part: HTTP {}", response.status().as_u16());
                }
                let etag = response.headers().get("etag").context("S3 omitted part ETag")?.to_str()?;
                complete.push_str(&format!("<Part><PartNumber>{number}</PartNumber><ETag>{}</ETag></Part>", xml_escape(etag)));
                if used < 8 << 20 {
                    break;
                }
            }
            if total != expected {
                bail!("stream length differs from Content-Length");
            }
            complete.push_str("</CompleteMultipartUpload>");
            let mut response = self.request(
                Method::POST,
                &key,
                &[("uploadId", &id)],
                &[("if-none-match", "*"), ("content-type", "application/xml")],
                complete.into_bytes(),
                LIMIT,
            )?;
            let status = response.status().as_u16();
            let mut xml = String::new();
            response.by_ref().take(65537).read_to_string(&mut xml)?;
            if xml.len() > 65536 {
                bail!("S3 completion response too large");
            }
            if status == 412 {
                return Ok(false);
            }
            if status != 200
                || !xml.contains("<CompleteMultipartUploadResult")
                || xml.contains("<Error")
                || aws::xml_text(&xml, "ETag").is_none()
            {
                bail!("S3 complete multipart: HTTP {status}");
            }
            Ok(true)
        })();
        if !matches!(result, Ok(true)) {
            self.abort(&key, &id).context("abort failed multipart upload")?;
        }
        result
    }

    /// Return the response stream without buffering the object in memory.
    pub fn get_stream(&self, key: &str) -> Result<Option<reqwest::blocking::Response>> {
        let response = self.request(Method::GET, &self.key(key), &[], &[], Vec::new(), Duration::from_secs(7200))?;
        match response.status().as_u16() {
            200 => Ok(Some(response)),
            404 => Ok(None),
            status => bail!("S3 get: HTTP {status}"),
        }
    }

    /// The status and body of one signed call.
    fn call(&self, method: Method, key: &str, query: &[(&str, &str)], headers: &[(&str, &str)], body: Vec<u8>) -> Result<Reply> {
        let limit = LIMIT + Duration::from_secs(body.len() as u64 / SLOWEST);
        let response = self.request(method, key, query, headers, body, limit)?;
        let status = response.status().as_u16();
        let headers = response.headers().clone();
        Ok(Reply { status, headers, body: response.bytes().map_err(reqwest::Error::without_url)?.to_vec() })
    }

    fn abort(&self, key: &str, id: &str) -> Result<()> {
        for attempt in 0..3 {
            let reply = self.call(Method::DELETE, key, &[("uploadId", id)], &[], Vec::new());
            match reply {
                Ok(reply) if matches!(reply.status, 200 | 204 | 404) => return Ok(()),
                Ok(reply) if attempt == 2 || (reply.status < 500 && reply.status != 429) => {
                    return Err(failure("S3 abort multipart", reply.status, &reply.body))
                }
                Err(error) if attempt == 2 => return Err(error),
                _ => std::thread::sleep(Duration::from_secs(attempt + 1)),
            }
        }
        unreachable!("the final abort attempt returns")
    }

    fn multipart(&self, key: &str, body: Vec<u8>, part_size: usize) -> Result<bool> {
        // Validate before creating an upload that would need manual cleanup.
        if part_size == 0 || part_size > S3_MAX_PART_BYTES || body.len().div_ceil(part_size) > S3_MAX_PARTS {
            bail!("S3 multipart object exceeds the part limits");
        }
        let reply = self.call(Method::POST, key, &[("uploads", "")], &[], Vec::new())?;
        if reply.status != 200 {
            return Err(failure("S3 create multipart", reply.status, &reply.body));
        }
        let id = aws::xml_text(&String::from_utf8_lossy(&reply.body), "UploadId")
            .filter(|s| !s.is_empty())
            .context("S3 create multipart returned no upload ID")?;
        let outcome = self.upload_parts(key, &id, body, part_size);
        if !matches!(outcome, Ok(true)) {
            if let Err(cleanup) = self.abort(key, &id) {
                bail!("S3 multipart {key}, upload {id}: {outcome:?}; cleanup failed: {cleanup:#}");
            }
        }
        outcome.with_context(|| format!("S3 multipart {key}, upload {id}"))
    }

    fn upload_parts(&self, key: &str, id: &str, body: Vec<u8>, part_size: usize) -> Result<bool> {
        let mut complete = String::from("<CompleteMultipartUpload>");
        for (index, start) in (0..body.len()).step_by(part_size).enumerate() {
            let number = (index + 1).to_string();
            let part = body[start..(start + part_size).min(body.len())].to_vec();
            let query = [("partNumber", number.as_str()), ("uploadId", id)];
            // UploadPart replaces only this part of this upload. Retrying the same bytes
            // after a lost response does not create another object or upload.
            let mut attempt = 0;
            let reply = loop {
                let result = self.call(Method::PUT, key, &query, &[], part.clone());
                let retry = match &result {
                    Err(_) => true,
                    Ok(r) => r.status == 429 || r.status >= 500,
                };
                if !retry || attempt == 2 {
                    break result?;
                }
                attempt += 1;
                std::thread::sleep(Duration::from_secs(attempt));
            };
            if reply.status != 200 {
                return Err(failure("S3 upload part", reply.status, &reply.body));
            }
            let etag = reply.headers.get("etag").context("S3 upload part returned no ETag")?.to_str()?;
            if etag.is_empty() {
                bail!("S3 upload part returned an empty ETag");
            }
            complete.push_str(&format!("<Part><PartNumber>{number}</PartNumber><ETag>{}</ETag></Part>", xml_escape(etag)));
        }
        complete.push_str("</CompleteMultipartUpload>");
        let reply = self.call(
            Method::POST,
            key,
            &[("uploadId", id)],
            &[("if-none-match", "*"), ("content-type", "application/xml")],
            complete.into_bytes(),
        )?;
        if reply.status == 412
            || (reply.status == 200
                && String::from_utf8_lossy(&reply.body).contains("<Error")
                && aws::xml_text(&String::from_utf8_lossy(&reply.body), "Code").as_deref() == Some("PreconditionFailed"))
        {
            return Ok(false);
        }
        // S3 can send HTTP 200 first, then an Error XML body. Only a complete result
        // confirms publication. A lost response remains an error, never false success.
        if reply.status != 200
            || !String::from_utf8_lossy(&reply.body).contains("<CompleteMultipartUploadResult")
            || String::from_utf8_lossy(&reply.body).contains("<Error")
            || aws::xml_text(&String::from_utf8_lossy(&reply.body), "ETag").is_none()
        {
            return Err(failure("S3 complete multipart", reply.status, &reply.body));
        }
        Ok(true)
    }
}

/// The service can echo credentials in XML. Keep response bodies out of errors.
fn failure(what: &str, status: u16, _reply: &[u8]) -> anyhow::Error {
    anyhow!("{what}: HTTP {status}")
}

fn body_timeout(bytes: u64) -> Duration {
    LIMIT + Duration::from_secs(bytes / SLOWEST)
}

fn read_error(error: &std::io::Error) -> anyhow::Error {
    if error.kind() == std::io::ErrorKind::TimedOut
        || error.get_ref().and_then(|e| e.downcast_ref::<reqwest::Error>()).is_some_and(reqwest::Error::is_timeout)
    {
        anyhow!("S3 get: timed out")
    } else {
        anyhow!("S3 get: {}", error.kind())
    }
}

fn send_error(error: anyhow::Error) -> anyhow::Error {
    if error.downcast_ref::<reqwest::Error>().is_some_and(reqwest::Error::is_timeout) {
        anyhow!("S3 get: timed out")
    } else {
        error
    }
}

fn retryable_status(status: u16) -> bool {
    status == 408 || status == 429 || status >= 500
}

fn header_str<'a>(headers: &'a reqwest::header::HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|value| value.to_str().ok()).map(str::trim).filter(|value| !value.is_empty())
}

enum AttemptOutcome<T> {
    Done(T),
    Retry(anyhow::Error),
    Fatal(anyhow::Error),
}

enum FirstChunk {
    Missing,
    Complete(Vec<u8>),
    Partial { first: Vec<u8>, total: u64, etag: Option<String> },
}

fn retry_sleep(base: Duration, attempt: u32) {
    if !base.is_zero() {
        std::thread::sleep(base.saturating_mul(attempt + 1));
    }
}

/// The most bytes that a read without a size bound reserves before its body arrives.
const UNBOUNDED_RESERVE: u64 = 8 << 20;

impl S3 {
    pub fn put_new(&self, key: &str, body: Vec<u8>) -> Result<bool> {
        let key = self.key(key);
        let key = key.as_str();
        if body.len() > MULTIPART_THRESHOLD {
            let part_size = S3_PART_BYTES.max(body.len().div_ceil(S3_MAX_PARTS));
            return self.multipart(key, body, part_size);
        }
        let reply = self.call(Method::PUT, key, &[], &[("if-none-match", "*")], body).with_context(|| format!("S3 put {key}"))?;
        match reply.status {
            200 => Ok(true),
            412 => Ok(false),
            _ => Err(failure(&format!("S3 put {key}"), reply.status, &reply.body)),
        }
    }

    pub fn list(&self, prefix: &str) -> Result<Vec<Object>> {
        Ok(self.list_delimited(prefix, None)?.0)
    }

    /// Immediate child prefixes; S3 applies the delimiter before paginating objects.
    pub fn folders(&self, prefix: &str) -> Result<Vec<String>> {
        Ok(self.list_delimited(prefix, Some("/"))?.1)
    }

    fn list_delimited(&self, prefix: &str, delimiter: Option<&str>) -> Result<(Vec<Object>, Vec<String>)> {
        let prefix = self.key(prefix);
        let (mut keys, mut token) = (Vec::new(), None::<String>);
        let mut folders = std::collections::BTreeSet::new();
        loop {
            let mut query = vec![("list-type", "2"), ("prefix", prefix.as_str())];
            if let Some(delimiter) = delimiter {
                query.push(("delimiter", delimiter));
            }
            if let Some(token) = &token {
                query.push(("continuation-token", token));
            }
            let reply = self.call(Method::GET, "", &query, &[], Vec::new())?;
            if reply.status != 200 {
                return Err(failure("S3 list", reply.status, &reply.body));
            }
            let xml = String::from_utf8(reply.body)?;
            if !xml.contains("<ListBucketResult") {
                bail!("S3 returned no object listing");
            }
            for item in xml.split("<CommonPrefixes>").skip(1) {
                let item = item.split("</CommonPrefixes>").next().unwrap_or(item);
                let folder = aws::xml_text(item, "Prefix").context("S3 folder has no prefix")?;
                let child = folder.strip_prefix(&prefix).and_then(|s| s.strip_suffix('/'));
                if !child.is_some_and(|s| !s.is_empty() && !s.contains('/')) {
                    bail!("S3 returned an invalid child prefix");
                }
                crate::paths::check_rel(folder.trim_end_matches('/'))?;
                folders.insert(folder.strip_prefix(&self.prefix).context("S3 folder is outside the prefix")?.to_string());
            }
            for item in xml.split("<Contents>").skip(1) {
                let item = item.split("</Contents>").next().unwrap_or(item);
                let key = aws::xml_text(item, "Key").context("S3 list entry has no key")?;
                let modified = aws::xml_text(item, "LastModified").context("S3 list entry has no time")?;
                let modified = chrono::DateTime::parse_from_rfc3339(&modified)?.timestamp();
                let relative = key.strip_prefix(&self.prefix).context("S3 returned a key outside the prefix")?;
                let size = aws::xml_text(item, "Size").and_then(|size| size.parse().ok());
                keys.push(Object { key: relative.to_string(), modified, size });
            }
            let next = aws::xml_text(&xml, "NextContinuationToken").filter(|t| !t.is_empty());
            if next.is_none() {
                if aws::xml_text(&xml, "IsTruncated").as_deref() == Some("true") {
                    bail!("S3 listing has no continuation token");
                }
                keys.sort_by(|a, b| a.key.cmp(&b.key));
                return Ok((keys, folders.into_iter().collect()));
            }
            if next == token {
                bail!("S3 listing repeats a continuation token");
            }
            token = next;
        }
    }
}

impl S3 {
    /// Resolve a short-lived command's credentials inside the caller's filesystem context.
    /// Read-only mounts retain their profile so later requests can refresh it.
    pub fn resolve_credentials(&mut self) -> Result<()> {
        if let Some(profile) = &self.profile {
            self.credentials = profile.credentials(&self.http)?;
            self.profile = None;
        }
        Ok(())
    }

    /// Parse the target without reading credentials or contacting AWS.
    pub fn unconnected(bucket: &str, prefix: &str) -> Result<Self> {
        let mut s =
            Self::new(bucket, "us-east-1", Credentials { key_id: String::new(), secret: String::new(), token: None }, None)?;
        let prefix = prefix.trim_matches('/');
        if !prefix.is_empty() {
            crate::paths::check_rel(prefix)?;
            s.prefix = format!("{prefix}/");
        }
        Ok(s)
    }

    pub fn with_env(bucket: &str, prefix: &str, env: &std::collections::HashMap<String, String>) -> Result<Self> {
        let credentials = Credentials {
            key_id: env.get("AWS_ACCESS_KEY_ID").cloned().unwrap_or_default(),
            secret: env.get("AWS_SECRET_ACCESS_KEY").cloned().unwrap_or_default(),
            token: env.get("AWS_SESSION_TOKEN").cloned(),
        };
        let profile = if credentials.key_id.is_empty() && credentials.secret.is_empty() {
            let name = env.get("AWS_PROFILE").map(String::as_str).filter(|s| !s.is_empty()).unwrap_or("default");
            Some(aws::profile::Profile::load_with_env(name, env)?)
        } else {
            None
        };
        let region = env
            .get("AWS_REGION")
            .or_else(|| env.get("AWS_DEFAULT_REGION"))
            .cloned()
            .or_else(|| profile.as_ref().and_then(|p| p.region.clone()))
            .unwrap_or_else(|| "us-east-1".into());
        let endpoint = env.get("AWS_ENDPOINT_URL_S3").or_else(|| env.get("AWS_ENDPOINT_URL")).cloned();
        let mut s = Self::new(bucket, &region, credentials, endpoint.as_deref())?;
        s.profile = profile;
        let prefix = prefix.trim_matches('/');
        if !prefix.is_empty() {
            crate::paths::check_rel(prefix)?;
            s.prefix = format!("{prefix}/");
        }
        Ok(s)
    }

    fn key(&self, key: &str) -> String {
        format!("{}{key}", self.prefix)
    }

    pub fn get(&self, key: &str) -> Result<Option<Vec<u8>>> {
        self.get_within(key, None)
    }

    /// `get` of an object of at most `limit` bytes: a larger body fails before more than `limit` bytes of it are read.
    pub fn get_within(&self, key: &str, limit: Option<u64>) -> Result<Option<Vec<u8>>> {
        self.get_within_with(key, limit, GET_CHUNK_BYTES, GET_RETRY_BASE, None)
    }

    fn get_within_with(
        &self,
        key: &str,
        limit: Option<u64>,
        chunk_bytes: u64,
        retry_base: Duration,
        timeout_override: Option<Duration>,
    ) -> Result<Option<Vec<u8>>> {
        let chunk_bytes = chunk_bytes.max(1);
        let full_key = self.key(key);
        if let Some(bound) = limit.filter(|&bound| bound <= chunk_bytes) {
            return self.get_single(key, &full_key, Some(bound), retry_base, timeout_override);
        }
        let first = self.get_first_chunk(key, &full_key, limit, chunk_bytes, retry_base, timeout_override)?;
        let (first_bytes, total, etag) = match first {
            FirstChunk::Missing => return Ok(None),
            FirstChunk::Complete(body) => return Ok(Some(body)),
            FirstChunk::Partial { first, total, etag } => (first, total, etag),
        };
        let initial_cap = total.min(limit.unwrap_or(UNBOUNDED_RESERVE)).max(first_bytes.len() as u64);
        let mut body = Vec::with_capacity(usize::try_from(initial_cap)?);
        body.extend_from_slice(&first_bytes);
        let mut offset = first_bytes.len() as u64;
        while offset < total {
            let end = offset.saturating_add(chunk_bytes - 1).min(total - 1);
            let part = self.get_range_chunk(
                &full_key,
                offset,
                end,
                total,
                etag.as_deref(),
                retry_base,
                timeout_override,
            )?;
            if part.is_empty() {
                bail!("S3 get: empty range response");
            }
            offset = offset.saturating_add(part.len() as u64);
            body.extend_from_slice(&part);
        }
        Ok(Some(body))
    }

    fn get_single(
        &self,
        key: &str,
        full_key: &str,
        limit: Option<u64>,
        retry_base: Duration,
        timeout_override: Option<Duration>,
    ) -> Result<Option<Vec<u8>>> {
        let timeout = timeout_override.unwrap_or_else(|| body_timeout(limit.unwrap_or(GET_CHUNK_BYTES)));
        for attempt in 0..GET_ATTEMPTS {
            let outcome = self.try_get_single(key, full_key, limit, timeout);
            match outcome {
                AttemptOutcome::Done(result) => return Ok(result),
                AttemptOutcome::Fatal(error) => return Err(error),
                AttemptOutcome::Retry(error) if attempt + 1 == GET_ATTEMPTS => return Err(error),
                AttemptOutcome::Retry(_) => retry_sleep(retry_base, attempt),
            }
        }
        unreachable!("the final get attempt returns")
    }

    fn try_get_single(
        &self,
        key: &str,
        full_key: &str,
        limit: Option<u64>,
        timeout: Duration,
    ) -> AttemptOutcome<Option<Vec<u8>>> {
        let response = match self.request(Method::GET, full_key, &[], &[], Vec::new(), timeout) {
            Ok(response) => response,
            Err(error) => return AttemptOutcome::Retry(send_error(error)),
        };
        match response.status().as_u16() {
            200 => Self::read_full_response(key, response, limit),
            404 => AttemptOutcome::Done(None),
            status if retryable_status(status) => AttemptOutcome::Retry(failure("S3 get", status, &[])),
            status => AttemptOutcome::Fatal(failure("S3 get", status, &[])),
        }
    }

    fn read_full_response(
        key: &str,
        response: reqwest::blocking::Response,
        limit: Option<u64>,
    ) -> AttemptOutcome<Option<Vec<u8>>> {
        use std::io::Read;
        // The advertised length reserves the body up front within `limit`; without one, at most `UNBOUNDED_RESERVE`,
        // and the body grows as its bytes arrive.
        let length = response.content_length();
        let reserve = length.unwrap_or(0).min(limit.unwrap_or(UNBOUNDED_RESERVE));
        let bound = limit.unwrap_or(u64::MAX);
        if length.is_some_and(|length| length > bound) {
            return AttemptOutcome::Fatal(anyhow!("remote object {key} exceeds its size bound ({bound} bytes)"));
        }
        let Ok(capacity) = usize::try_from(reserve) else {
            return AttemptOutcome::Fatal(anyhow!("remote object {key} exceeds addressable memory"));
        };
        let mut body = Vec::with_capacity(capacity);
        // The service can echo credentials in its errors: only the kind of a read error is kept.
        if let Err(error) = response.take(bound.saturating_add(1)).read_to_end(&mut body) {
            return AttemptOutcome::Retry(read_error(&error));
        }
        if body.len() as u64 > bound {
            return AttemptOutcome::Fatal(anyhow!("remote object {key} exceeds its size bound ({bound} bytes)"));
        }
        if length.is_some_and(|expected| body.len() as u64 != expected) {
            return AttemptOutcome::Retry(anyhow!("S3 get: unexpected end of file"));
        }
        AttemptOutcome::Done(Some(body))
    }

    fn get_first_chunk(
        &self,
        key: &str,
        full_key: &str,
        limit: Option<u64>,
        chunk_bytes: u64,
        retry_base: Duration,
        timeout_override: Option<Duration>,
    ) -> Result<FirstChunk> {
        let range_end = match limit {
            Some(0) => 0,
            Some(bound) => (chunk_bytes - 1).min(bound - 1),
            None => chunk_bytes - 1,
        };
        let range = super::http::Range::Closed(0, range_end).header();
        let timeout = timeout_override.unwrap_or_else(|| body_timeout(range_end.saturating_add(1)));
        for attempt in 0..GET_ATTEMPTS {
            let outcome = self.try_get_first_chunk(key, full_key, limit, &range, range_end, timeout);
            match outcome {
                AttemptOutcome::Done(result) => return Ok(result),
                AttemptOutcome::Fatal(error) => return Err(error),
                AttemptOutcome::Retry(error) if attempt + 1 == GET_ATTEMPTS => return Err(error),
                AttemptOutcome::Retry(_) => retry_sleep(retry_base, attempt),
            }
        }
        unreachable!("the final first-chunk attempt returns")
    }

    fn try_get_first_chunk(
        &self,
        key: &str,
        full_key: &str,
        limit: Option<u64>,
        range: &str,
        range_end: u64,
        timeout: Duration,
    ) -> AttemptOutcome<FirstChunk> {
        use std::io::Read;
        let response = match self.request(Method::GET, full_key, &[], &[("range", range)], Vec::new(), timeout) {
            Ok(response) => response,
            Err(error) => return AttemptOutcome::Retry(send_error(error)),
        };
        match response.status().as_u16() {
            404 => AttemptOutcome::Done(FirstChunk::Missing),
            416 => {
                if header_str(response.headers(), "content-range") == Some("bytes */0") {
                    AttemptOutcome::Done(FirstChunk::Complete(Vec::new()))
                } else {
                    AttemptOutcome::Fatal(failure("S3 get", 416, &[]))
                }
            }
            200 => match Self::read_full_response(key, response, limit) {
                AttemptOutcome::Done(Some(body)) => AttemptOutcome::Done(FirstChunk::Complete(body)),
                AttemptOutcome::Done(None) => AttemptOutcome::Done(FirstChunk::Missing),
                AttemptOutcome::Retry(error) => AttemptOutcome::Retry(error),
                AttemptOutcome::Fatal(error) => AttemptOutcome::Fatal(error),
            },
            206 => {
                let Some(cr_raw) = header_str(response.headers(), "content-range") else {
                    return AttemptOutcome::Fatal(anyhow!("S3 get: 206 response missing Content-Range"));
                };
                let Ok(cr) = super::http::ContentRange::parse(cr_raw) else {
                    return AttemptOutcome::Fatal(anyhow!("S3 get: invalid Content-Range"));
                };
                if cr.start != 0 || cr.end > range_end {
                    return AttemptOutcome::Fatal(anyhow!("S3 get: unexpected Content-Range"));
                }
                if let Some(bound) = limit.filter(|&bound| cr.total > bound) {
                    return AttemptOutcome::Fatal(anyhow!("remote object {key} exceeds its size bound ({bound} bytes)"));
                }
                let etag = header_str(response.headers(), "etag").map(str::to_string);
                let expected = cr.end - cr.start + 1;
                let Ok(capacity) = usize::try_from(expected) else {
                    return AttemptOutcome::Fatal(anyhow!("S3 get: range chunk exceeds addressable memory"));
                };
                let mut part = Vec::with_capacity(capacity);
                if let Err(error) = response.take(expected.saturating_add(1)).read_to_end(&mut part) {
                    return AttemptOutcome::Retry(read_error(&error));
                }
                if part.len() as u64 > expected {
                    return AttemptOutcome::Fatal(anyhow!("S3 get: range response exceeded Content-Range"));
                }
                if part.len() as u64 != expected {
                    return AttemptOutcome::Retry(anyhow!("S3 get: unexpected end of file"));
                }
                if cr.end + 1 == cr.total {
                    AttemptOutcome::Done(FirstChunk::Complete(part))
                } else {
                    AttemptOutcome::Done(FirstChunk::Partial { first: part, total: cr.total, etag })
                }
            }
            status if retryable_status(status) => AttemptOutcome::Retry(failure("S3 get", status, &[])),
            status => AttemptOutcome::Fatal(failure("S3 get", status, &[])),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn get_range_chunk(
        &self,
        full_key: &str,
        start: u64,
        end: u64,
        total: u64,
        etag: Option<&str>,
        retry_base: Duration,
        timeout_override: Option<Duration>,
    ) -> Result<Vec<u8>> {
        let range = super::http::Range::Closed(start, end).header();
        let expected = end - start + 1;
        let timeout = timeout_override.unwrap_or_else(|| body_timeout(expected));
        for attempt in 0..GET_ATTEMPTS {
            let outcome = self.try_get_range_chunk(full_key, start, end, total, &range, etag, timeout);
            match outcome {
                AttemptOutcome::Done(part) => return Ok(part),
                AttemptOutcome::Fatal(error) => return Err(error),
                AttemptOutcome::Retry(error) if attempt + 1 == GET_ATTEMPTS => return Err(error),
                AttemptOutcome::Retry(_) => retry_sleep(retry_base, attempt),
            }
        }
        unreachable!("the final range-chunk attempt returns")
    }

    #[allow(clippy::too_many_arguments)]
    fn try_get_range_chunk(
        &self,
        full_key: &str,
        start: u64,
        end: u64,
        total: u64,
        range: &str,
        etag: Option<&str>,
        timeout: Duration,
    ) -> AttemptOutcome<Vec<u8>> {
        use std::io::Read;
        let mut headers = Vec::with_capacity(2);
        headers.push(("range", range));
        if let Some(etag) = etag {
            headers.push(("if-match", etag));
        }
        let response = match self.request(Method::GET, full_key, &[], &headers, Vec::new(), timeout) {
            Ok(response) => response,
            Err(error) => return AttemptOutcome::Retry(send_error(error)),
        };
        match response.status().as_u16() {
            206 => {
                let Some(cr_raw) = header_str(response.headers(), "content-range") else {
                    return AttemptOutcome::Fatal(anyhow!("S3 get: 206 response missing Content-Range"));
                };
                let Ok(cr) = super::http::ContentRange::parse(cr_raw) else {
                    return AttemptOutcome::Fatal(anyhow!("S3 get: invalid Content-Range"));
                };
                if cr.start != start || cr.end > end || cr.total != total {
                    return AttemptOutcome::Fatal(anyhow!("S3 get: unexpected Content-Range"));
                }
                if let Some(expected_etag) = etag {
                    if let Some(actual_etag) = header_str(response.headers(), "etag") {
                        if actual_etag != expected_etag {
                            return AttemptOutcome::Fatal(anyhow!("S3 get: object ETag changed during ranged read"));
                        }
                    }
                }
                let expected = cr.end - cr.start + 1;
                let Ok(capacity) = usize::try_from(expected) else {
                    return AttemptOutcome::Fatal(anyhow!("S3 get: range chunk exceeds addressable memory"));
                };
                let mut part = Vec::with_capacity(capacity);
                if let Err(error) = response.take(expected.saturating_add(1)).read_to_end(&mut part) {
                    return AttemptOutcome::Retry(read_error(&error));
                }
                if part.len() as u64 > expected {
                    return AttemptOutcome::Fatal(anyhow!("S3 get: range response exceeded Content-Range"));
                }
                if part.len() as u64 != expected {
                    return AttemptOutcome::Retry(anyhow!("S3 get: unexpected end of file"));
                }
                AttemptOutcome::Done(part)
            }
            412 => AttemptOutcome::Fatal(anyhow!("S3 get: object changed during ranged read (HTTP 412)")),
            status if retryable_status(status) => AttemptOutcome::Retry(failure("S3 get", status, &[])),
            status => AttemptOutcome::Fatal(failure("S3 get", status, &[])),
        }
    }

    pub fn delete(&self, key: &str) -> Result<()> {
        let reply = self.call(Method::DELETE, &self.key(key), &[], &[], Vec::new())?;
        match reply.status {
            200 | 204 | 404 => Ok(()),
            _ => Err(failure("S3 delete", reply.status, &reply.body)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_errors_do_not_repeat_response_secrets() {
        let response = b"<Error><Code>private-access-key</Code><Message>private-token</Message></Error>";
        let error = failure("S3 put", 403, response).to_string();
        assert_eq!(error, "S3 put: HTTP 403");
    }

    /// Run against a disposable MinIO endpoint in the Linux integration VM.
    #[test]
    #[ignore = "requires LAYR_TEST_S3_BUCKET and caller AWS environment"]
    fn conditional_multipart_encrypted_round_trip() {
        let env: std::collections::HashMap<String, String> = std::env::vars().collect();
        let bucket = env.get("LAYR_TEST_S3_BUCKET").expect("test bucket");
        let prefix = format!("unit-{}", uuid::Uuid::now_v7());
        let s3 = S3::with_env(bucket, &prefix, &env).unwrap();
        let create = s3.call(Method::PUT, "", &[], &[], Vec::new()).unwrap();
        assert!(matches!(create.status, 200 | 409));
        let identity = super::super::keys::generate_identity();
        let recipient = super::super::keys::recipient_of(&identity).unwrap();
        let mut plaintext = vec![0u8; 11 << 20];
        use rand::RngCore;
        rand::rngs::OsRng.fill_bytes(&mut plaintext);
        let ciphertext = super::super::keys::encrypt(&recipient, &plaintext).unwrap();
        let object = s3.key("multipart.age");
        assert!(s3.multipart(&object, ciphertext.clone(), 5 << 20).unwrap());
        assert!(!s3.multipart(&object, ciphertext.clone(), 5 << 20).unwrap());
        let fetched = s3.get("multipart.age").unwrap().unwrap();
        assert_eq!(fetched, ciphertext);
        assert_eq!(super::super::keys::decrypt(&identity, &fetched).unwrap(), plaintext);
        assert!(s3.put_new("odd space & name", b"original".to_vec()).unwrap());
        assert!(!s3.put_new("odd space & name", b"replacement".to_vec()).unwrap());
        assert_eq!(s3.get("odd space & name").unwrap().unwrap(), b"original");
        let objects = s3.list("").unwrap();
        assert_eq!(objects.len(), 2);
        for object in objects {
            s3.delete(&object.key).unwrap();
        }
        assert!(s3.list("").unwrap().is_empty());
    }
}

#[cfg(test)]
#[path = "s3_stream_tests.rs"]
mod stream_tests;
