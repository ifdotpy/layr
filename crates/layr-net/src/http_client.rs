//! Single metered HTTP gateway for the entire Layr workspace (`reqwest` is confined here).

use anyhow::{Context, Result, anyhow, bail};
use bytes::Bytes;
use http::{Method, StatusCode};
use layr_objects::{
    cost::{Cost, NetOp, add, inc, record_net_op},
    fsutil::lossy,
};
use reqwest::Url;
use serde::{Serialize, de::DeserializeOwned};
use serde_json::from_slice;
use std::{
    fmt,
    io::{self, Error, ErrorKind::*, Read, Write},
    net::{SocketAddr, TcpStream},
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

type LoopbackResult<T> = std::result::Result<T, LoopbackError>;

const MAX_REDIRECTS: usize = 10;
const MAX_ACK_DRAIN_BYTES: usize = 64 * 1024;

fn fallback_tls() -> rustls::ClientConfig {
    let roots = rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    rustls::ClientConfig::builder_with_provider(Arc::new(rustls::crypto::aws_lc_rs::default_provider()))
        .with_safe_default_protocol_versions()
        .expect("rustls protocol versions")
        .with_root_certificates(roots)
        .with_no_client_auth()
}

fn path_len(url: &str) -> usize {
    url.split_once("://").and_then(|(_, r)| r.find('/').map(|i| r.len() - i)).unwrap_or(url.len())
}

fn to_status(s: reqwest::StatusCode) -> StatusCode {
    StatusCode::from_u16(s.as_u16()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR)
}

fn parse_loopback(addr: &str) -> Option<SocketAddr> {
    addr.parse::<SocketAddr>()
        .ok()
        .filter(|a| a.ip().is_loopback())
        .or_else(|| addr.strip_prefix("localhost:").and_then(|p| p.parse().ok()).map(|p| SocketAddr::from(([127, 0, 0, 1], p))))
}

/// Parse Layr Cloud project-scoped URL (`<origin>[/<prefix>]/p/<project>`).
pub fn parse_cloud_scope_url(base_url: &str, replace_project: &str) -> Result<Option<(String, String, String)>> {
    let mut url = Url::parse(base_url).with_context(|| format!("invalid remote URL '{base_url}'"))?;
    let mut segs = url
        .path_segments()
        .into_iter()
        .flatten()
        .map(|seg| {
            let bad = || anyhow!("remote URL '{base_url}' has a bad or path-changing escape in '{seg}'");
            let mut parts = seg.split('%');
            let mut out = parts.next().unwrap_or_default().as_bytes().to_vec();
            for p in parts {
                let h = p.get(..2).filter(|h| h.bytes().all(|c| c.is_ascii_hexdigit())).ok_or_else(bad)?;
                out.extend([u8::from_str_radix(h, 16)?].iter().chain(&p.as_bytes()[2..]));
            }
            String::from_utf8(out).ok().filter(|d| !d.contains(['/', '\0'])).ok_or_else(bad)
        })
        .collect::<Result<Vec<_>>>()?;
    while segs.last().is_some_and(String::is_empty) {
        segs.pop();
    }
    let Some(at) = segs.iter().position(|s| s == "p") else { return Ok(None) };
    let [scoped] = &segs[at + 1..] else {
        bail!("remote URL '{base_url}' is a Layr Cloud route but not <origin>/v2/p/<project> without a query or fragment");
    };
    if scoped.is_empty() || url.query().is_some() || url.fragment().is_some() {
        bail!("remote URL '{base_url}' is a Layr Cloud route but not <origin>/v2/p/<project> without a query or fragment");
    }
    let (shown, scoped) = (url.to_string(), scoped.clone());
    if let Ok(mut ps) = url.path_segments_mut() {
        ps.pop_if_empty().pop().push(replace_project);
    }
    Ok(Some((shown, scoped, url.to_string())))
}

pub fn file_url_to_path(raw: &str) -> Option<PathBuf> {
    Url::parse(raw).ok()?.to_file_path().ok()
}

fn same_origin(a: &Url, b: &Url) -> bool {
    a.scheme() == b.scheme() && a.host_str() == b.host_str() && a.port_or_known_default() == b.port_or_known_default()
}

#[derive(Clone, Debug)]
pub struct MeteredHttpClient {
    inner: reqwest::Client,
}

impl MeteredHttpClient {
    pub fn default_client() -> Result<Self> {
        Self::new(Duration::from_secs(120), Some(Duration::from_secs(2)))
    }

    pub fn new(timeout: Duration, connect_timeout: Option<Duration>) -> Result<Self> {
        let make = || {
            #[expect(clippy::disallowed_methods)]
            let mut b = reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .pool_max_idle_per_host(64)
                .tcp_nodelay(true)
                .tcp_keepalive(Some(Duration::from_secs(30)))
                .timeout(timeout);
            if let Some(ct) = connect_timeout {
                b = b.connect_timeout(ct);
            }
            b
        };
        let inner =
            make().build().or_else(|_| make().use_preconfigured_tls(fallback_tls()).build()).context("build HTTP client")?;
        Ok(Self { inner })
    }

    /// Execute an HTTP request, manually following up to `MAX_REDIRECTS` redirects so every
    /// network hop is metered in `Cost::NetRequests`, `NetBytesSent`, and `NetBytesReceived`.
    pub async fn send(
        &self,
        op: NetOp,
        mut method: Method,
        url: &str,
        headers: &[(&str, &str)],
        body: Vec<u8>,
    ) -> Result<MeteredResponse> {
        let mut body = Bytes::from(body);
        let mut cur_url = url.to_string();
        let mut strip_auth = false;
        for hop in 0..=MAX_REDIRECTS {
            inc(Cost::NetRequests);
            add(Cost::NetBytesSent, (path_len(&cur_url) + body.len()) as u64);
            record_net_op(op);
            let hop_hdrs: Vec<_> = if strip_auth {
                headers
                    .iter()
                    .copied()
                    .filter(|(k, _)| {
                        !k.eq_ignore_ascii_case("authorization")
                            && !k.eq_ignore_ascii_case("x-layr-sig")
                            && !k.eq_ignore_ascii_case("x-layr-peer")
                            && !k.eq_ignore_ascii_case("x-layr-ts")
                            && !k.eq_ignore_ascii_case("x-amz-security-token")
                            && !k.eq_ignore_ascii_case("cookie")
                    })
                    .collect()
            } else {
                headers.to_vec()
            };
            let send_body = if matches!(method, Method::GET | Method::HEAD) { Bytes::new() } else { body.clone() };
            let resp = self.send_inner(method.clone(), &cur_url, &hop_hdrs, send_body).await?;
            let status = resp.status();
            let is_redir = matches!(
                status,
                StatusCode::MOVED_PERMANENTLY
                    | StatusCode::FOUND
                    | StatusCode::SEE_OTHER
                    | StatusCode::TEMPORARY_REDIRECT
                    | StatusCode::PERMANENT_REDIRECT
            );
            if !is_redir {
                return Ok(resp);
            }
            let Some(loc) = resp.header("location").map(str::to_string) else {
                return Ok(resp);
            };
            // S3 region redirects carry `x-amz-bucket-region` and are re-signed by SigV4S3Client.
            if resp.header("x-amz-bucket-region").is_some() {
                return Ok(resp);
            }
            if hop == MAX_REDIRECTS {
                bail!("HTTP request {url} exceeded {MAX_REDIRECTS} redirects");
            }
            let base = Url::parse(&cur_url).with_context(|| format!("parse redirect base {cur_url}"))?;
            let next = base.join(&loc).with_context(|| format!("resolve redirect location '{loc}'"))?;
            if !same_origin(&base, &next) {
                strip_auth = true;
            }
            if status == StatusCode::SEE_OTHER
                || (matches!(status, StatusCode::MOVED_PERMANENTLY | StatusCode::FOUND) && method == Method::POST)
            {
                method = Method::GET;
                body.clear();
            }
            resp.drain_body().await;
            cur_url = next.to_string();
        }
        unreachable!()
    }

    pub fn send_blocking(
        &self,
        op: NetOp,
        method: Method,
        url: &str,
        headers: &[(&str, &str)],
        body: Vec<u8>,
    ) -> Result<MeteredBufferedResponse> {
        let (me, u) = (self.clone(), url.to_string());
        let hdrs: Vec<(String, String)> = headers.iter().map(|&(k, v)| (k.into(), v.into())).collect();
        crate::protocol::block_on_net(async move {
            let refs: Vec<(&str, &str)> = hdrs.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
            let resp = me.send(op, method, &u, &refs, body).await?;
            let status = resp.status();
            let rh: Vec<_> = resp
                .inner
                .headers()
                .iter()
                .filter_map(|(k, v)| Some((k.as_str().to_ascii_lowercase(), v.to_str().ok()?.to_string())))
                .collect();
            Ok(MeteredBufferedResponse { status, headers: rh, body: resp.bytes().await? })
        })
    }

    async fn send_inner(&self, method: Method, url: &str, headers: &[(&str, &str)], body: Bytes) -> Result<MeteredResponse> {
        let m = reqwest::Method::from_bytes(method.as_str().as_bytes()).context("invalid HTTP method")?;
        let mut req = self.inner.request(m, url);
        for &(k, v) in headers {
            req = req.header(k, v);
        }
        if !body.is_empty() {
            req = req.body(body);
        }
        Ok(MeteredResponse { inner: req.send().await.with_context(|| format!("HTTP request {url}"))? })
    }

    #[cfg(test)]
    pub async fn send_test(&self, method: Method, url: &str, headers: &[(&str, &str)], body: Vec<u8>) -> Result<MeteredResponse> {
        self.send_inner(method, url, headers, Bytes::from(body)).await
    }
}

pub struct MeteredResponse {
    inner: reqwest::Response,
}

impl MeteredResponse {
    pub fn status(&self) -> StatusCode {
        to_status(self.inner.status())
    }
    pub fn header(&self, name: &str) -> Option<&str> {
        self.inner.headers().get(name).and_then(|v| v.to_str().ok())
    }
    pub async fn bytes(self) -> Result<Vec<u8>> {
        let raw = self.inner.bytes().await?;
        add(Cost::NetBytesReceived, raw.len() as u64);
        Ok(raw.to_vec())
    }
    /// Stream response chunks with an upper byte bound before buffering, charging wire bytes.
    pub async fn bytes_bounded(mut self, max_len: usize) -> Result<Vec<u8>> {
        if let Some(cl) = self.inner.content_length()
            && cl as usize > max_len
        {
            bail!("HTTP response body ({cl} bytes) exceeds limit of {max_len} bytes");
        }
        let mut out = vec![];
        while let Some(chunk) = self.inner.chunk().await? {
            add(Cost::NetBytesReceived, chunk.len() as u64);
            if out.len().saturating_add(chunk.len()) > max_len {
                bail!("HTTP response body exceeds limit of {max_len} bytes");
            }
            out.extend_from_slice(&chunk);
        }
        Ok(out)
    }
    pub async fn bytes_decoded(self, max_len: usize) -> Result<Vec<u8>> {
        let zstd = self.header("content-encoding").is_some_and(|v| v.trim().eq_ignore_ascii_case("zstd"));
        let raw = self.bytes_bounded(max_len).await?;
        if zstd { layr_objects::zstd_decompress_bounded(&raw, max_len) } else { Ok(raw) }
    }
    /// Drain a small acknowledgment body so received wire bytes are metered and keep-alive pools reuse the socket.
    pub async fn drain_body(mut self) {
        let mut read = 0usize;
        while let Ok(Some(chunk)) = self.inner.chunk().await {
            add(Cost::NetBytesReceived, chunk.len() as u64);
            read = read.saturating_add(chunk.len());
            if read >= MAX_ACK_DRAIN_BYTES {
                break;
            }
        }
    }
    pub async fn text(self) -> Result<String> {
        Ok(lossy(&self.bytes().await?).into_owned())
    }
    pub async fn text_bounded(self, max_len: usize) -> Result<String> {
        Ok(lossy(&self.bytes_bounded(max_len).await?).into_owned())
    }
    pub async fn json<T: DeserializeOwned>(self) -> Result<T> {
        Ok(from_slice(&self.bytes().await?)?)
    }
    pub async fn ensure_ok(self, label: &str) -> Result<Self> {
        let status = self.status();
        if status.is_success() {
            return Ok(self);
        }
        let body = self.text_bounded(64 * 1024).await.unwrap_or_default();
        let hint = if body.contains("unknown v2 endpoint") {
            "; a Layr Cloud remote URL must name this project: <origin>/v2/p/<project>"
        } else {
            ""
        };
        bail!("{label} failed ({status}): {}{hint}", body.trim())
    }
}

pub struct MeteredBufferedResponse {
    status: StatusCode,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl MeteredBufferedResponse {
    pub fn status(&self) -> StatusCode {
        self.status
    }
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }
    pub fn bytes(self) -> Vec<u8> {
        self.body
    }
    pub fn json<T: DeserializeOwned>(self) -> Result<T> {
        Ok(from_slice(&self.body)?)
    }
    pub fn ensure_ok(self, label: &str) -> Result<Self> {
        if self.status.is_success() {
            return Ok(self);
        }
        bail!("{label} ({}): {}", self.status, lossy(&self.body))
    }
}

/// Loopback-only HTTP/1.1 IPC client over `TcpStream` (never touches external hosts or `reqwest`).
#[derive(Clone, Debug)]
pub struct LocalLoopbackClient {
    connect_timeout: Duration,
    timeout: Duration,
    bearer: Option<String>,
}

#[derive(Debug)]
pub struct LoopbackError(Error);
impl LoopbackError {
    pub fn is_connect(&self) -> bool {
        matches!(self.0.kind(), ConnectionRefused | NotConnected)
    }
    pub fn is_timeout(&self) -> bool {
        matches!(self.0.kind(), TimedOut | WouldBlock)
    }
}
impl fmt::Display for LoopbackError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}
impl std::error::Error for LoopbackError {}

pub struct LoopbackResponse {
    status: StatusCode,
    body: Vec<u8>,
}
impl LoopbackResponse {
    pub fn status(&self) -> StatusCode {
        self.status
    }
    pub fn text(self) -> Result<String> {
        Ok(lossy(&self.body).into_owned())
    }
    pub fn json<T: DeserializeOwned>(self) -> Result<T> {
        Ok(from_slice(&self.body)?)
    }
}

struct DeadlineStream {
    stream: TcpStream,
    deadline: Instant,
}
impl DeadlineStream {
    fn remaining(&self) -> io::Result<Duration> {
        let rem = self.deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() { Err(Error::new(TimedOut, "loopback request timed out")) } else { Ok(rem) }
    }
}
impl Read for DeadlineStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let rem = self.remaining()?;
        let _ = self.stream.set_read_timeout(Some(rem));
        self.stream.read(buf)
    }
}
impl Write for DeadlineStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let rem = self.remaining()?;
        let _ = self.stream.set_write_timeout(Some(rem));
        self.stream.write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        let rem = self.remaining()?;
        let _ = self.stream.set_write_timeout(Some(rem));
        self.stream.flush()
    }
}

impl LocalLoopbackClient {
    pub fn new(connect_timeout: Duration, timeout: Duration) -> Result<Self> {
        Ok(Self { connect_timeout, timeout, bearer: None })
    }
    pub fn with_bearer(mut self, token: Option<&str>) -> Self {
        self.bearer = token.map(str::to_owned);
        self
    }
    pub fn connect_stream(&self, addr: &str) -> LoopbackResult<TcpStream> {
        let sa =
            parse_loopback(addr).ok_or_else(|| LoopbackError(Error::new(PermissionDenied, format!("non-loopback '{addr}'"))))?;
        #[expect(clippy::disallowed_methods)]
        let stream = TcpStream::connect_timeout(&sa, self.connect_timeout.min(self.timeout)).map_err(LoopbackError)?;
        let _ = stream.set_nodelay(true);
        Ok(stream)
    }
    pub fn exchange_raw(
        &self,
        method: &str,
        addr: &str,
        path: &str,
        auth_bearer: Option<&str>,
        payload: &[u8],
        verify_content_length: bool,
    ) -> LoopbackResult<(u16, Vec<u8>)> {
        let deadline = Instant::now() + self.timeout;
        let stream = self.connect_stream(addr)?;
        let mut ds = DeadlineStream { stream, deadline };
        layr_objects::fsutil::http1_exchange(&mut ds, method, path, auth_bearer, payload, verify_content_length)
            .map_err(LoopbackError)
    }
    fn exchange(&self, method: &str, addr: &str, path: &str, payload: &[u8]) -> LoopbackResult<LoopbackResponse> {
        let (code, body) = self.exchange_raw(method, addr, path, self.bearer.as_deref(), payload, false)?;
        Ok(LoopbackResponse { status: StatusCode::from_u16(code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR), body })
    }
    pub fn get(&self, addr: &str, path: &str) -> LoopbackResult<LoopbackResponse> {
        self.exchange("GET", addr, path, &[])
    }
    pub fn post_json<B: Serialize + ?Sized>(&self, addr: &str, path: &str, body: &B) -> LoopbackResult<LoopbackResponse> {
        let payload = serde_json::to_vec(body).map_err(|e| LoopbackError(Error::other(e)))?;
        self.exchange("POST", addr, path, &payload)
    }
    pub fn post_empty(&self, addr: &str, path: &str) -> LoopbackResult<LoopbackResponse> {
        self.exchange("POST", addr, path, &[])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    #[test]
    fn cross_origin_redirect_strips_auth_cookie_and_amz_security_token() {
        let dst = TcpListener::bind("127.0.0.1:0").unwrap();
        let dst_port = dst.local_addr().unwrap().port();
        let src = TcpListener::bind("127.0.0.1:0").unwrap();
        let src_port = src.local_addr().unwrap().port();

        let t_src = std::thread::spawn(move || {
            let (mut s, _) = src.accept().unwrap();
            let mut buf = [0u8; 2048];
            let _ = s.read(&mut buf);
            let resp = format!(
                "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{dst_port}/target\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            s.write_all(resp.as_bytes()).unwrap();
        });
        let t_dst = std::thread::spawn(move || {
            let (mut s, _) = dst.accept().unwrap();
            let mut buf = [0u8; 4096];
            let n = s.read(&mut buf).unwrap();
            let req = String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase();
            s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok").unwrap();
            req
        });

        let client = MeteredHttpClient::new(Duration::from_secs(5), None).unwrap();
        let resp = client
            .send_blocking(
                layr_objects::cost::net_op::peer::HEALTH,
                Method::GET,
                &format!("http://127.0.0.1:{src_port}/start"),
                &[("authorization", "Bearer secret"), ("cookie", "sid=secret"), ("x-amz-security-token", "aws-session-secret")],
                vec![],
            )
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let received = t_dst.join().unwrap();
        t_src.join().unwrap();
        assert!(!received.contains("authorization:"), "leaked authorization header: {received}");
        assert!(!received.contains("cookie:"), "leaked cookie header: {received}");
        assert!(!received.contains("x-amz-security-token:"), "leaked x-amz-security-token header: {received}");
    }
}
