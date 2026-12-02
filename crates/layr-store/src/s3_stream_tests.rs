use super::*;
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    sync::{Arc, Mutex},
};

#[derive(Debug)]
struct Call {
    method: String,
    target: String,
    length: usize,
    conditional: bool,
}
fn server(count: usize) -> (S3, Arc<Mutex<Vec<Call>>>, std::thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let calls = Arc::new(Mutex::new(Vec::new()));
    let saved = calls.clone();
    let worker = std::thread::spawn(move || {
        for _ in 0..count {
            let (mut socket, _) = listener.accept().unwrap();
            socket.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
            let mut input = BufReader::new(&mut socket);
            let mut line = String::new();
            input.read_line(&mut line).unwrap();
            let mut parts = line.split_whitespace();
            let method = parts.next().unwrap().to_string();
            let target = parts.next().unwrap().to_string();
            let mut length = 0;
            let mut conditional = false;
            loop {
                line.clear();
                input.read_line(&mut line).unwrap();
                if line == "\r\n" {
                    break;
                }
                if let Some((name, value)) = line.split_once(':') {
                    if name.eq_ignore_ascii_case("if-none-match") && value.trim() == "*" {
                        conditional = true;
                    }
                    if name.eq_ignore_ascii_case("content-length") {
                        length = value.trim().parse().unwrap();
                    }
                }
            }
            let mut remaining = length;
            let mut block = [0u8; 65536];
            while remaining > 0 {
                let size = remaining.min(block.len());
                input.read_exact(&mut block[..size]).unwrap();
                remaining -= size;
            }
            saved.lock().unwrap().push(Call { method: method.clone(), target: target.clone(), length, conditional });
            let body = if method == "POST" && target.contains("uploads=") {
                "<InitiateMultipartUploadResult><UploadId>test-upload</UploadId></InitiateMultipartUploadResult>"
            } else if method == "POST" {
                "<CompleteMultipartUploadResult><ETag>test-etag</ETag></CompleteMultipartUploadResult>"
            } else {
                ""
            };
            write!(
                socket,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nETag: \"part-etag\"\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        }
    });
    let s3 = S3::new(
        "bucket",
        "us-east-1",
        Credentials { key_id: "test".into(), secret: "test-secret".into(), token: None },
        Some(&endpoint),
    )
    .unwrap();
    (s3, calls, worker)
}
#[test]
fn folder_listing_uses_delimiter_and_follows_common_prefix_pages() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let worker = std::thread::spawn(move || {
        for page in 0..2 {
            let (mut socket, _) = listener.accept().unwrap();
            socket.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut input = BufReader::new(&mut socket);
            let mut line = String::new();
            input.read_line(&mut line).unwrap();
            let target = line.split_whitespace().nth(1).unwrap();
            let url = reqwest::Url::parse(&format!("http://localhost{target}")).unwrap();
            let query: std::collections::BTreeMap<_, _> = url.query_pairs().into_owned().collect();
            assert_eq!(query.get("prefix").map(String::as_str), Some("store/overlays/"));
            assert_eq!(query.get("delimiter").map(String::as_str), Some("/"));
            assert_eq!(query.get("continuation-token").map(String::as_str), (page == 1).then_some("next"));
            loop {
                line.clear();
                input.read_line(&mut line).unwrap();
                if line == "\r\n" {
                    break;
                }
            }
            let body = if page == 0 {
                "<ListBucketResult><CommonPrefixes><Prefix>store/overlays/a/</Prefix></CommonPrefixes><IsTruncated>true</IsTruncated><NextContinuationToken>next</NextContinuationToken></ListBucketResult>"
            } else {
                "<ListBucketResult><CommonPrefixes><Prefix>store/overlays/b &amp; c/</Prefix></CommonPrefixes><IsTruncated>false</IsTruncated></ListBucketResult>"
            };
            write!(socket, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
        }
    });
    let mut s3 = S3::new(
        "bucket",
        "us-east-1",
        Credentials { key_id: "test".into(), secret: "secret".into(), token: None },
        Some(&endpoint),
    )
    .unwrap();
    s3.prefix = "store/".into();
    assert_eq!(s3.folders("overlays/").unwrap(), ["overlays/a/", "overlays/b & c/"]);
    worker.join().unwrap();
}

#[test]
fn stream_uses_eight_mib_parts_and_conditional_completion() {
    let (s3, calls, worker) = server(4);
    let size = (8 << 20) + 7;
    assert!(s3.put_stream_new("files/test.age", &mut std::io::repeat(7).take(size), size, size).unwrap());
    worker.join().unwrap();
    let calls = calls.lock().unwrap();
    let parts: Vec<_> = calls.iter().filter(|c| c.method == "PUT").collect();
    assert_eq!(parts.iter().map(|c| c.length).collect::<Vec<_>>(), [8 << 20, 7]);
    assert!(calls.last().unwrap().target.contains("uploadId=test-upload"));
    assert!(calls.last().unwrap().conditional, "completion must never replace an existing object");
}
#[test]
fn overflow_aborts_and_declared_oversize_never_starts_upload() {
    let (s3, calls, worker) = server(2);
    assert!(s3.put_stream_new("files/test.age", &mut std::io::repeat(1).take(17), 16, 16).is_err());
    worker.join().unwrap();
    let calls = calls.lock().unwrap();
    assert_eq!(calls.last().unwrap().method, "DELETE");
    assert!(!calls.iter().any(|c| c.method == "PUT"));
    assert!(s3.put_stream_new("files/test.age", &mut std::io::empty(), 17, 16).is_err());
}
#[test]
fn disconnect_after_a_part_aborts_without_completing() {
    struct Disconnected(u64);
    impl Read for Disconnected {
        fn read(&mut self, output: &mut [u8]) -> std::io::Result<usize> {
            if self.0 == 0 {
                return Err(std::io::Error::new(std::io::ErrorKind::ConnectionReset, "test disconnect"));
            }
            let n = output.len().min(self.0 as usize);
            output[..n].fill(8);
            self.0 -= n as u64;
            Ok(n)
        }
    }
    let (s3, calls, worker) = server(3);
    assert!(s3.put_stream_new("files/test.age", &mut Disconnected(8 << 20), 16 << 20, 16 << 20).is_err());
    worker.join().unwrap();
    let calls = calls.lock().unwrap();
    assert_eq!(calls[1].method, "PUT");
    assert_eq!(calls[2].method, "DELETE");
    assert!(!calls.iter().any(|c| c.method == "POST" && c.target.contains("uploadId=")));
}

/// A read without a size bound does not reserve the length that the server advertises: a body that claims a petabyte
/// and ends early fails as a short read.
#[test]
fn an_unbounded_get_reserves_no_advertised_length() -> Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let endpoint = format!("http://{}", listener.local_addr()?);
    let worker = std::thread::spawn(move || -> std::io::Result<()> {
        let (mut socket, _) = listener.accept()?;
        socket.set_read_timeout(Some(Duration::from_secs(10)))?;
        let mut input = BufReader::new(&mut socket);
        let mut line = String::new();
        while line != "\r\n" {
            line.clear();
            if input.read_line(&mut line)? == 0 {
                return Err(std::io::ErrorKind::UnexpectedEof.into());
            }
        }
        write!(socket, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\nshort", 1u64 << 50)
    });
    let credentials = Credentials { key_id: "test".into(), secret: "test-secret".into(), token: None };
    let s3 = S3::new("bucket", "us-east-1", credentials, Some(&endpoint))?;
    assert!(s3.get_within_with("object", None, GET_CHUNK_BYTES, Duration::ZERO, None).is_err());
    worker.join().map_err(|_| anyhow!("the test server panicked"))??;
    Ok(())
}

fn read_request_headers(socket: &mut std::net::TcpStream) -> std::io::Result<std::collections::BTreeMap<String, String>> {
    socket.set_read_timeout(Some(Duration::from_secs(5)))?;
    let mut input = BufReader::new(socket);
    let mut line = String::new();
    if input.read_line(&mut line)? == 0 {
        return Err(std::io::ErrorKind::UnexpectedEof.into());
    }
    let mut headers = std::collections::BTreeMap::new();
    loop {
        line.clear();
        if input.read_line(&mut line)? == 0 {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        if line == "\r\n" {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
        }
    }
    Ok(headers)
}

#[test]
fn ranged_get_assembles_multi_chunk_object_with_if_match() -> Result<()> {
    let payload = b"0123456789abcdefXYZ".to_vec();
    let expected = payload.clone();
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let endpoint = format!("http://{}", listener.local_addr()?);
    let seen = Arc::new(Mutex::new(Vec::<(Option<String>, Option<String>)>::new()));
    let saved = seen.clone();
    let worker = std::thread::spawn(move || -> std::io::Result<()> {
        for _ in 0..5 {
            let (mut socket, _) = listener.accept()?;
            let headers = read_request_headers(&mut socket)?;
            let range = headers.get("range").cloned();
            let if_match = headers.get("if-match").cloned();
            saved.lock().unwrap().push((range.clone(), if_match));
            let parsed = super::super::http::Range::parse(range.as_deref().unwrap()).unwrap();
            let (start, end) = parsed.resolve(payload.len() as u64).unwrap();
            let slice = &payload[usize::try_from(start).unwrap()..=usize::try_from(end).unwrap()];
            write!(
                socket,
                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{}\r\nContent-Length: {}\r\nETag: \"v1\"\r\nConnection: close\r\n\r\n",
                payload.len(),
                slice.len(),
            )?;
            socket.write_all(slice)?;
        }
        Ok(())
    });
    let credentials = Credentials { key_id: "test".into(), secret: "test-secret".into(), token: None };
    let s3 = S3::new("bucket", "us-east-1", credentials, Some(&endpoint))?;
    let got = s3.get_within_with("big.pack", Some(expected.len() as u64), 4, Duration::ZERO, None)?.unwrap();
    worker.join().map_err(|_| anyhow!("test server panicked"))??;
    assert_eq!(got, expected);
    let calls = seen.lock().unwrap();
    assert_eq!(
        *calls,
        vec![
            (Some("bytes=0-3".into()), None),
            (Some("bytes=4-7".into()), Some("\"v1\"".into())),
            (Some("bytes=8-11".into()), Some("\"v1\"".into())),
            (Some("bytes=12-15".into()), Some("\"v1\"".into())),
            (Some("bytes=16-18".into()), Some("\"v1\"".into())),
        ]
    );
    Ok(())
}

#[test]
fn ranged_get_retries_dropped_chunk_without_restarting_earlier_chunks() -> Result<()> {
    let payload = b"AAAABBBBCC".to_vec();
    let expected = payload.clone();
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let endpoint = format!("http://{}", listener.local_addr()?);
    let ranges = Arc::new(Mutex::new(Vec::<String>::new()));
    let saved = ranges.clone();
    let worker = std::thread::spawn(move || -> std::io::Result<()> {
        let mut second_chunk_attempts = 0u32;
        for _ in 0..5 {
            let (mut socket, _) = listener.accept()?;
            let headers = read_request_headers(&mut socket)?;
            let range = headers.get("range").cloned().unwrap();
            saved.lock().unwrap().push(range.clone());
            if range == "bytes=4-7" {
                second_chunk_attempts += 1;
                if second_chunk_attempts == 1 {
                    write!(socket, "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")?;
                    continue;
                }
                if second_chunk_attempts == 2 {
                    // Send a truncated body and close the socket mid-chunk.
                    write!(
                        socket,
                        "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 4-7/10\r\nContent-Length: 4\r\nETag: \"v1\"\r\nConnection: close\r\n\r\nBB"
                    )?;
                    continue;
                }
            }
            let parsed = super::super::http::Range::parse(&range).unwrap();
            let (start, end) = parsed.resolve(payload.len() as u64).unwrap();
            let slice = &payload[usize::try_from(start).unwrap()..=usize::try_from(end).unwrap()];
            write!(
                socket,
                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{}\r\nContent-Length: {}\r\nETag: \"v1\"\r\nConnection: close\r\n\r\n",
                payload.len(),
                slice.len(),
            )?;
            socket.write_all(slice)?;
        }
        Ok(())
    });
    let credentials = Credentials { key_id: "test".into(), secret: "test-secret".into(), token: None };
    let s3 = S3::new("bucket", "us-east-1", credentials, Some(&endpoint))?;
    let got = s3.get_within_with("resumable.pack", None, 4, Duration::ZERO, None)?.unwrap();
    worker.join().map_err(|_| anyhow!("test server panicked"))??;
    assert_eq!(got, expected);
    assert_eq!(
        *ranges.lock().unwrap(),
        vec!["bytes=0-3", "bytes=4-7", "bytes=4-7", "bytes=4-7", "bytes=8-9"]
    );
    Ok(())
}

#[test]
fn ranged_get_handles_empty_object_416_and_enforces_size_limit_before_next_chunk() -> Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let endpoint = format!("http://{}", listener.local_addr()?);
    let worker = std::thread::spawn(move || -> std::io::Result<()> {
        // 1. Empty object -> 416 bytes */0
        let (mut socket, _) = listener.accept()?;
        let _ = read_request_headers(&mut socket)?;
        write!(
            socket,
            "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */0\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        )?;
        // 2. Oversize total reported in Content-Range -> must stop after first response without fetching more
        let (mut socket, _) = listener.accept()?;
        let _ = read_request_headers(&mut socket)?;
        write!(
            socket,
            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-3/100\r\nContent-Length: 4\r\nConnection: close\r\n\r\nabcd"
        )?;
        Ok(())
    });
    let credentials = Credentials { key_id: "test".into(), secret: "test-secret".into(), token: None };
    let s3 = S3::new("bucket", "us-east-1", credentials, Some(&endpoint))?;
    assert_eq!(s3.get_within_with("empty", None, 4, Duration::ZERO, None)?, Some(Vec::new()));
    let err = s3.get_within_with("too-big", Some(50), 4, Duration::ZERO, None).unwrap_err().to_string();
    assert!(err.contains("exceeds its size bound (50 bytes)"), "{err}");
    worker.join().map_err(|_| anyhow!("test server panicked"))??;
    Ok(())
}

#[test]
fn ranged_get_rejects_etag_change_412_and_accepts_200_fallback() -> Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let endpoint = format!("http://{}", listener.local_addr()?);
    let worker = std::thread::spawn(move || -> std::io::Result<()> {
        // 1a. First chunk returns ETag "v1"
        let (mut socket, _) = listener.accept()?;
        let _ = read_request_headers(&mut socket)?;
        write!(
            socket,
            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-3/8\r\nContent-Length: 4\r\nETag: \"v1\"\r\nConnection: close\r\n\r\nabcd"
        )?;
        // 1b. Second chunk returns 412 Precondition Failed
        let (mut socket, _) = listener.accept()?;
        let headers = read_request_headers(&mut socket)?;
        assert_eq!(headers.get("if-match").map(String::as_str), Some("\"v1\""));
        write!(socket, "HTTP/1.1 412 Precondition Failed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")?;
        // 2. Server ignores Range and replies 200 OK with full object
        let (mut socket, _) = listener.accept()?;
        let _ = read_request_headers(&mut socket)?;
        write!(socket, "HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\nwhole!")?;
        Ok(())
    });
    let credentials = Credentials { key_id: "test".into(), secret: "test-secret".into(), token: None };
    let s3 = S3::new("bucket", "us-east-1", credentials, Some(&endpoint))?;
    let err = s3.get_within_with("mutated", None, 4, Duration::ZERO, None).unwrap_err().to_string();
    assert!(err.contains("HTTP 412"), "{err}");
    let fallback = s3.get_within_with("no-range", None, 4, Duration::ZERO, None)?.unwrap();
    assert_eq!(fallback, b"whole!");
    worker.join().map_err(|_| anyhow!("test server panicked"))??;
    Ok(())
}

#[test]
fn get_reports_timeout_clearly_without_leaking_body() -> Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let endpoint = format!("http://{}", listener.local_addr()?);
    let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
    let worker = std::thread::spawn(move || -> std::io::Result<()> {
        for _ in 0..GET_ATTEMPTS {
            let (mut socket, _) = listener.accept()?;
            let _ = read_request_headers(&mut socket)?;
            write!(socket, "HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\npartial")?;
            socket.flush()?;
            let _ = done_rx.recv_timeout(Duration::from_millis(500));
        }
        Ok(())
    });
    let credentials = Credentials { key_id: "test".into(), secret: "test-secret".into(), token: None };
    let s3 = S3::new("bucket", "us-east-1", credentials, Some(&endpoint))?;
    let err = s3
        .get_within_with("stalled", Some(100), 1024, Duration::ZERO, Some(Duration::from_millis(120)))
        .unwrap_err()
        .to_string();
    let _ = done_tx.send(());
    assert_eq!(err, "S3 get: timed out");
    worker.join().map_err(|_| anyhow!("test server panicked"))??;
    Ok(())
}
