//! The Git fsmonitor hook never lets Git trust a clean result for an interval no host saw.
//! When the host does not answer, Git checks every file and keeps a token that is not a change
//! log position. A host that comes back later (a remount or a restarted extension, with an empty
//! change log) must not answer that token with "nothing changed".
#![cfg(unix)]

use std::fs;
use std::io::{Read, Write};
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};

use crate::support::{RepoFixture, layr_bin};

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git").current_dir(dir).args(args).output().unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// A control endpoint that answers every `/_host/fsmonitor` query like a fresh host: a new
/// generation with no recorded change. `tracks` says whether it lists files open for writing.
/// Returns the request lines it saw.
fn fresh_host(home: &Path, tracks: bool) -> Arc<Mutex<Vec<String>>> {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let sock = layr_objects::fsutil::short_uds_path(home, &format!("host-fresh-{}-{seq}.sock", std::process::id()), "layr-fh");
    let _ = fs::remove_file(&sock);
    let listener = UnixListener::bind(&sock).unwrap();
    let addr = sock.to_string_lossy().into_owned();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&seen);
    std::thread::spawn(move || {
        for mut conn in listener.incoming().flatten() {
            let mut req = Vec::new();
            let mut buf = [0u8; 4096];
            while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                match conn.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => req.extend_from_slice(&buf[..n]),
                }
            }
            let line = String::from_utf8_lossy(&req).lines().next().unwrap_or_default().to_owned();
            log.lock().unwrap().push(line);
            let body = format!(r#"{{"token":"layr:9:1","paths":[],"tracks_writable_opens":{tracks}}}"#);
            let _ = write!(
                conn,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    let state = serde_json::json!({
        "pid": std::process::id(), "listen_addr": "127.0.0.1:0", "control_addr": addr,
        "vfs_backend": "fuse", "uring_available": false, "started_at": 0,
    });
    fs::write(home.join("host.json"), serde_json::to_vec(&state).unwrap()).unwrap();
    seen
}

#[test]
fn offline_fsmonitor_token_makes_git_recheck_after_the_host_returns() {
    let fx = RepoFixture::init("fsmonitor-offline", "demo");
    let main = &fx.main;
    fs::write(main.join("a"), "one\n").unwrap();
    fx.layr(main, ["snap", "-m", "a"]).ok().unwrap();
    let hook = format!("'{}' --home '{}' --project demo --line main git fsmonitor", layr_bin().display(), fx.sb.home().display());
    git(main, &["config", "--worktree", "core.fsmonitor", &hook]);
    git(main, &["config", "--worktree", "core.fsmonitorHookVersion", "2"]);

    // No host: Git checks every file, finds the tree clean and marks the entries valid.
    let out =
        Command::new("git").current_dir(main).args(["status", "--porcelain"]).env("GIT_TRACE_FSMONITOR", "1").output().unwrap();
    assert!(out.status.success() && out.stdout.is_empty(), "{out:?}");
    let trace = String::from_utf8_lossy(&out.stderr);
    assert!(
        trace.contains("mark_fsmonitor_clean 'a'") && trace.contains("write fsmonitor extension successful 'layr:offline'"),
        "{trace}"
    );

    // A host comes back with an empty change log; the edit happened while nobody watched.
    let seen = fresh_host(fx.sb.home(), true);
    fs::write(main.join("a"), "two, longer\n").unwrap();
    assert_eq!(git(main, &["status", "--porcelain"]), " M a\n");
    assert!(
        seen.lock().unwrap().iter().any(|l| l.contains("/_host/fsmonitor") && l.contains("token=layr%3Aoffline")),
        "{seen:?}"
    );
}

/// A host that does not list files open for writing (an older extension) may miss a write
/// through a shared mapping: Git checks every file instead of trusting its empty answer.
#[test]
fn a_host_without_writable_open_tracking_is_not_trusted() {
    let fx = RepoFixture::init("fsmonitor-untracked-opens", "demo");
    let main = &fx.main;
    fs::write(main.join("a"), "one\n").unwrap();
    fx.layr(main, ["snap", "-m", "a"]).ok().unwrap();
    let hook = format!("'{}' --home '{}' --project demo --line main git fsmonitor", layr_bin().display(), fx.sb.home().display());
    git(main, &["config", "--worktree", "core.fsmonitor", &hook]);
    git(main, &["config", "--worktree", "core.fsmonitorHookVersion", "2"]);
    // A complete host: Git keeps its position token.
    let _complete = fresh_host(fx.sb.home(), true);
    assert_eq!(git(main, &["status", "--porcelain"]), "");
    // The same position from a host that cannot see mapped writes is not trusted.
    let seen = fresh_host(fx.sb.home(), false);
    fs::write(main.join("a"), "two, longer\n").unwrap();
    let out =
        Command::new("git").current_dir(main).args(["status", "--porcelain"]).env("GIT_TRACE_FSMONITOR", "1").output().unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout), " M a\n");
    let trace = String::from_utf8_lossy(&out.stderr);
    assert!(
        trace.contains("read fsmonitor extension successful 'layr:9:1'") && trace.contains("successful 'layr:offline'"),
        "{trace}"
    );
    assert!(seen.lock().unwrap().iter().any(|l| l.contains("token=layr%3A9%3A1")), "{seen:?}");
}
