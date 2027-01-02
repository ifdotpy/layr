//! Exercise the same ProjectVfs, control socket and manifest that Swift uses.
use super::*;
use crate::{cmd_vcs, context::CliCtx};
use layr_vfs_fskit::*;
use std::ffi::CString;

struct Volume(*mut LayrProjectVfsHandle);

impl Volume {
    fn open(repo: &Repo) -> Self {
        let objects = CString::new(repo.home.join("objects").as_os_str().as_encoded_bytes()).unwrap();
        let project = CString::new(repo.project_dir.as_os_str().as_encoded_bytes()).unwrap();
        unsafe {
            let v = Self(layr_vfs_project_open(objects.as_ptr(), project.as_ptr(), 42));
            assert!(!v.0.is_null());
            assert_eq!(layr_vfs_project_start_control(v.0, std::ptr::null()), 0);
            v
        }
    }

    fn lookup(&self, parent: u64, name: &str) -> u64 {
        let mut attr = LayrVfsAttr::default();
        assert_eq!(unsafe { layr_vfs_lookup(self.0, parent, name.as_ptr().cast(), name.len(), &mut attr) }, 0);
        attr.ino
    }

    fn create(&self, line: &str, name: &str) -> i32 {
        let parent = self.lookup(LAYR_VFS_LINES_DIR_INO, line);
        unsafe {
            layr_vfs_create_v2(
                self.0,
                parent,
                name.as_ptr().cast(),
                name.len(),
                0o644,
                &mut LayrVfsAttr::default(),
                std::ptr::null_mut(),
            )
        }
    }

    fn readlink(&self, line: &str, name: &str) -> Vec<u8> {
        let ino = self.lookup(self.lookup(LAYR_VFS_LINES_DIR_INO, line), name);
        let mut buf = vec![0; 128];
        let mut len = 0;
        assert_eq!(unsafe { layr_vfs_readlink(self.0, ino, buf.as_mut_ptr().cast(), buf.len(), &mut len) }, 0);
        buf.truncate(len);
        buf
    }
}

impl Drop for Volume {
    fn drop(&mut self) {
        unsafe { layr_vfs_project_close(self.0) }
    }
}

fn setup() -> Result<(Repo, CliCtx, MountLineRequest)> {
    let home = std::env::temp_dir().join(format!("fs{:x}", uuid::Uuid::now_v7().as_u128() as u32));
    let repo = Repo::init(&home, "p")?;
    let ctx = CliCtx::resolve(Some(home), Some("p".into()), Some("old".into()), false)?;
    let line = repo.line_new("old", None, None)?;
    let req = MountLineRequest {
        project: repo.project.clone(),
        line_name: line.name.clone(),
        mount_point: line.path.clone(),
        state_dir: repo.project_dir.join("vfs-state").join(line.storage_key()).display().to_string(),
        baseline_mtime: 42,
        layer_heads: line.layer_heads,
        managed_links: BTreeMap::new(),
        use_uring: false,
        write_policy: WritePolicy::default(),
    };
    ensure_fskit_manifest(&repo)?;
    Ok((repo, ctx, req))
}

fn reply_json(mut stream: impl std::io::Read + std::io::Write, route: &str, body: serde_json::Value) {
    use std::io::{BufRead, BufReader};
    let mut lines = BufReader::new(&mut stream).lines().map(|line| line.unwrap());
    assert!(lines.next().unwrap().starts_with(route));
    for line in lines {
        if line.is_empty() {
            break;
        }
    }
    let body = body.to_string();
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
}

fn control_reply(repo: &Repo, route: &'static str, body: serde_json::Value) -> Result<std::thread::JoinHandle<()>> {
    let sock = fskit_sock_path(&repo.home, &repo.project);
    let listener = std::os::unix::net::UnixListener::bind(&sock)?;
    Ok(std::thread::spawn(move || {
        reply_json(listener.accept().unwrap().0, route, body);
        std::fs::remove_file(sock).unwrap();
    }))
}

#[test]
fn who_else_ignores_only_untrusted_predecessors() -> Result<()> {
    let (repo, _, _) = setup()?;
    let host = |name: &'static str, tracks: bool| {
        let sock = layr_objects::fsutil::short_uds_path(&repo.home, &format!("host-test-{name}.sock"), "layr-ht");
        let _ = std::fs::remove_file(&sock);
        let listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        let addr = sock.to_string_lossy().into_owned();
        let state = serde_json::json!({
            "pid": std::process::id(), "listen_addr": "127.0.0.1:0", "control_addr": addr,
            "vfs_backend": "linux-fuse3", "uring_available": false, "started_at": 0,
        });
        let server = std::thread::spawn(move || {
            reply_json(
                listener.accept().unwrap().0,
                "GET /_host/who-else?project=p&path=a ",
                serde_json::json!({
                    "covered_lines": [name], "dirty_lines": [name], "tracks_writable_opens": tracks,
                }),
            );
            let _ = std::fs::remove_file(sock);
        });
        (state, server)
    };
    for tracks in [false, true] {
        let (mut current, server) = host("new", true);
        let (old, predecessor) = host("old", tracks);
        current["predecessor"] = old;
        std::fs::write(repo.home.join("host.json"), current.to_string())?;
        let live = host_try_who_else(&repo.home, "p", "a").unwrap();
        server.join().unwrap();
        predecessor.join().unwrap();
        assert_eq!(live.get("new"), Some(&true));
        assert_eq!(live.get("old"), tracks.then_some(&true));
    }
    std::fs::remove_dir_all(&repo.home)?;
    Ok(())
}

fn register_unmounted_line(repo: &Repo, name: &str) -> Result<layr_core::LineRecord> {
    let mut line = repo.get_line("old")?.unwrap();
    line.name = name.into();
    line.path = repo.project_dir.join("lines").join(name).display().to_string();
    line.storage_id = Some(Repo::new_line_storage_id());
    line.mount_kind = "fuse".into();
    line.attached_ref = Some(format!("refs/heads/{name}"));
    std::fs::create_dir(&line.path)?;
    repo.prepare_fuse_git(&line)?;
    repo.register_fuse_line(&line)?;
    Ok(line)
}

#[test]
fn who_else_requires_writable_open_tracking_for_coverage() -> Result<()> {
    let (repo, _, _) = setup()?;
    let line = register_unmounted_line(&repo, "live")?;
    let body = serde_json::json!({
        "covered_lines": ["live"], "dirty_lines": [], "lower_by_line": {"live": repo.line_head_trees(&line)?},
    });
    for (tracks, write_dirty, expect_ok) in
        [(None, None, false), (Some(false), None, false), (Some(false), Some(true), true), (Some(true), None, true)]
    {
        let mut req_body = body.clone();
        if let Some(value) = tracks {
            req_body["tracks_writable_opens"] = value.into();
        }
        if let Some(value) = write_dirty {
            req_body["write_dirty_tracking"] = value.into();
        }
        let server = control_reply(&repo, "GET /_host/who-else?path=a ", req_body)?;
        let live = host_try_who_else_verified(&repo, "a");
        server.join().unwrap();
        let report = repo.who_else("main", "a", live.as_ref())?;
        if expect_ok {
            assert_eq!(live.unwrap().get("live"), Some(&false));
            assert!(report.uncovered_lines.is_empty());
        } else {
            assert!(live.is_none(), "{live:?}");
            assert_eq!(report.uncovered_lines, ["live"]);
        }
    }
    std::fs::remove_dir_all(&repo.home)?;
    Ok(())
}

#[test]
fn legacy_native_checkpoint_requires_writable_open_tracking() -> Result<()> {
    let (repo, ctx, req) = setup()?;
    write_macos_fskit_manifest(&repo.home, &req, || Ok(()))?;
    let server =
        control_reply(&repo, "GET /_host/fsmonitor?", serde_json::json!({"token":"layr:1:1", "paths":[], "dirty_paths":[]}))?;
    let result = cmd_vcs::execute_checkpoint_save(&ctx, None);
    server.join().unwrap();
    assert!(result.unwrap_err().to_string().contains("does not track files open for writing"));
    std::fs::remove_dir_all(&repo.home)?;
    Ok(())
}

#[test]
fn stale_project_control_does_not_block_independent_native_lines() -> Result<()> {
    let (repo, ctx, req) = setup()?;
    std::fs::write(repo.project_dir.join("layrfs2.ctl"), b"stale")?;
    cmd_vcs::query_status(&ctx, false)?;
    cmd_vcs::execute_checkpoint_save(&ctx, None)?;
    cmd_vcs::fork_line(&repo, "copy".into(), "old".into(), &[])?;
    cmd_vcs::close_line_checked(&ctx, &repo, "copy", false)?;
    write_macos_fskit_manifest(&repo.home, &req, || Ok(()))?;
    cmd_vcs::query_status(&ctx, false)?;
    let files = Path::new(&req.state_dir).join("epochs/0/files");
    std::fs::create_dir_all(&files)?;
    std::fs::write(files.join("edited"), b"keep")?;
    assert!(cmd_vcs::execute_checkpoint_save(&ctx, None).is_err());
    assert!(cmd_vcs::close_line_checked(&ctx, &repo, "old", false).is_err());
    assert!(repo.get_line("old")?.is_some());
    cmd_vcs::close_line_checked(&ctx, &repo, "old", true)?;
    std::fs::remove_dir_all(&repo.home)?;
    Ok(())
}

#[test]
fn crashed_linux_host_does_not_prevent_forced_close() -> Result<()> {
    let (repo, ctx, _) = setup()?;
    register_unmounted_line(&repo, "offline")?;
    std::fs::write(
        repo.home.join("host.json"),
        serde_json::json!({
            "pid": 1, "listen_addr": "127.0.0.1:0", "control_addr": "127.0.0.1:0",
            "vfs_backend": "linux-fuse3", "uring_available": false, "started_at": 0,
        })
        .to_string(),
    )?;
    assert!(load_host_state(&repo.home).is_some());
    assert!(cmd_vcs::close_line_checked(&ctx, &repo, "offline", false).is_err());
    cmd_vcs::close_line_checked(&ctx, &repo, "offline", true)?;
    assert!(repo.get_line("offline")?.is_none());
    std::fs::remove_dir_all(&repo.home)?;
    Ok(())
}

#[test]
fn legacy_native_line_cannot_drop_volume_edits_live_or_offline() -> Result<()> {
    let (repo, ctx, mut req) = setup()?;
    let volume = Volume::open(&repo);
    mount_fskit(&repo.home, &mut req, None)?;
    write_macos_fskit_manifest(&repo.home, &req, || Ok(()))?;
    let clean = fskit_monitor(&repo, "old")?.unwrap();
    assert_eq!(volume.create("old", "unsaved"), 0);
    // The native checkout cannot show the volume's edit, so the radar reports the line uncovered.
    let live = host_try_who_else(&repo.home, "p", "unsaved");
    assert_eq!(live.as_ref().and_then(|m| m.get("old")), Some(&true));
    let who = repo.who_else("main", "unsaved", live.as_ref())?;
    assert_eq!((who.matches.len(), who.uncovered_lines), (0, vec!["old".to_owned()]));
    assert_eq!(host_unmount_checked(&repo.home, "p", "old", Some(&clean.token))?, Detach::Stale);
    assert!(cmd_vcs::close_line_checked(&ctx, &repo, "old", false).is_err());
    assert!(cmd_vcs::fork_line(&repo, "copy".into(), "old".into(), &[]).is_err());
    assert!(repo.get_line("copy")?.is_none());
    assert_eq!(fskit_monitor(&repo, "old")?.unwrap().dirty_paths.unwrap(), ["unsaved"]);
    drop(volume);
    assert!(cmd_vcs::close_line_checked(&ctx, &repo, "old", false).is_err());
    assert!(cmd_vcs::fork_line(&repo, "copy".into(), "old".into(), &[]).is_err());
    assert!(repo.get_line("old")?.is_some());
    assert!(Path::new(&req.state_dir).join("journal.bin").exists());
    cmd_vcs::close_line_checked(&ctx, &repo, "old", true)?;
    assert!(repo.get_line("old")?.is_none());
    std::fs::remove_dir_all(&repo.home)?;
    Ok(())
}

#[test]
fn live_fork_and_remount_keep_policy_and_child_links() -> Result<()> {
    let (repo, _, mut req) = setup()?;
    let volume = Volume::open(&repo);
    req.write_policy.deny_write.push("blocked".into());
    mount_fskit(&repo.home, &mut req, None)?;
    assert_eq!(volume.create("old", "input"), 0);
    req.line_name = "child".into();
    req.state_dir.push_str("-child");
    req.managed_links.insert(".git".into(), "/child.git".into());
    req.managed_links.insert("build".into(), "/build-cache".into());
    req.write_policy = Default::default();
    mount_fskit(&repo.home, &mut req, Some("old"))?;
    assert_eq!(volume.create("child", "input"), -libc::EEXIST);
    assert_eq!(volume.create("child", "blocked"), -libc::EROFS);
    assert_eq!(volume.readlink("child", ".git"), b"/child.git");
    assert_eq!(req.write_policy.deny_write, ["blocked"]);
    assert!(write_macos_fskit_manifest(&repo.home, &req, || bail!("registration failed")).is_err());
    write_macos_fskit_manifest(&repo.home, &req, || Ok(()))?;
    assert!(matches!(
        host_try_switch_base(&repo.home, "p", "child", Some(43), req.layer_heads.clone(), false, vec!["input".into()]),
        SwitchBaseStatus::Switched
    ));
    // Preserving switch (`None`) keeps `baselineMtime == 43` on both live FSKit and manifest,
    // and Linux `SwitchBaseRequest` wire JSON remains deserializable by v2.24.3 hosts (`i64`).
    assert!(matches!(
        host_try_switch_base(&repo.home, "p", "child", None, req.layer_heads.clone(), false, vec!["input".into()]),
        SwitchBaseStatus::Switched
    ));
    let manifest_raw: Value = serde_json::from_slice(&fs::read(repo.project_dir.join("layrfs2-project.json"))?)?;
    assert_eq!(manifest_raw["lines"][0]["baselineMtime"], 43);
    #[derive(Deserialize)]
    struct LegacySwitchBase {
        #[allow(dead_code)]
        baseline_mtime: i64,
    }
    let wire = serde_json::to_vec(&SwitchBaseRequest {
        project: "p".into(),
        line_name: "child".into(),
        baseline_mtime: 43,
        keep_baseline: true,
        layer_heads: req.layer_heads.clone(),
        reset_upper: false,
        clear_paths: vec![],
    })?;
    let _: LegacySwitchBase = serde_json::from_slice(&wire)?;
    let parent = volume.lookup(LAYR_VFS_LINES_DIR_INO, "child");
    assert_eq!(
        unsafe { layr_vfs_unlink_v2(volume.0, parent, c"build".as_ptr(), 5, std::ptr::null_mut(), std::ptr::null_mut()) },
        0
    );
    assert_eq!(volume.create("child", "build"), 0);
    drop(volume);

    let manifest: serde_json::Value = serde_json::from_slice(&std::fs::read(repo.project_dir.join("layrfs2-project.json"))?)?;
    let child = &manifest["lines"][0];
    assert!(child.get("managedLinks").is_none());
    assert_eq!(child["baselineMtime"], 43);
    let volume = Volume::open(&repo);
    let layers = CString::new(child["layersJSON"].as_str().unwrap())?;
    let dir = CString::new(child["dir"].as_str().unwrap())?;
    assert_eq!(unsafe { layr_vfs_add_line(volume.0, c"child".as_ptr(), dir.as_ptr(), layers.as_ptr(), 43) }, 0);
    assert_eq!(volume.readlink("child", ".git"), b"/child.git");
    let parent = volume.lookup(LAYR_VFS_LINES_DIR_INO, "child");
    let ino = volume.lookup(parent, "build");
    let mut len = 0;
    assert_eq!(unsafe { layr_vfs_readlink(volume.0, ino, std::ptr::null_mut(), 0, &mut len) }, -libc::EINVAL);
    assert_eq!(volume.create("child", "blocked"), -libc::EROFS);
    assert_eq!(volume.create("child", "allowed"), 0);
    let token = fskit_monitor(&repo, "child")?.unwrap().token;
    assert_eq!(host_unmount_checked(&repo.home, "p", "child", Some(&token))?, Detach::Checked);
    drop(volume);
    std::fs::remove_dir_all(&repo.home)?;
    Ok(())
}

#[test]
fn legacy_fskit_host_without_keep_baseline_advances_baseline_and_manifest() -> Result<()> {
    use std::io::{BufRead, BufReader, Read, Write};
    let (repo, _, req) = setup()?;
    write_macos_fskit_manifest(&repo.home, &req, || Ok(()))?;
    let sock = fskit_sock_path(&repo.home, &repo.project);
    let listener = std::os::unix::net::UnixListener::bind(&sock)?;
    let server = std::thread::spawn(move || -> Value {
        // 1. Older v2.24.3 FSKit /_host/health has `partial_switch_base: true` without `keep_baseline`.
        reply_json(listener.accept().unwrap().0, "GET /_host/health ", serde_json::json!({ "partial_switch_base": true }));
        // 2. Capture the /_host/switch-base JSON body and reply like v2.24.3 (`{"ok": true}`).
        let mut stream = listener.accept().unwrap().0;
        let mut reader = BufReader::new(&mut stream);
        let mut req_line = String::new();
        reader.read_line(&mut req_line).unwrap();
        assert!(req_line.starts_with("POST /_host/switch-base "));
        let mut clen = 0usize;
        loop {
            let mut h = String::new();
            reader.read_line(&mut h).unwrap();
            let t = h.trim();
            if t.is_empty() {
                break;
            }
            if let Some(v) = t.strip_prefix("Content-Length:").or_else(|| t.strip_prefix("content-length:")) {
                clen = v.trim().parse().unwrap();
            }
        }
        let mut body = vec![0u8; clen];
        reader.read_exact(&mut body).unwrap();
        let sent: Value = serde_json::from_slice(&body).unwrap();
        let resp = r#"{"ok":true}"#;
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp}",
            resp.len()
        )
        .unwrap();
        let _ = std::fs::remove_file(&sock);
        sent
    });

    assert!(matches!(
        host_try_switch_base(&repo.home, "p", "old", None, req.layer_heads.clone(), false, vec!["a".into()]),
        SwitchBaseStatus::Switched
    ));
    let sent = server.join().unwrap();
    let sent_bm = sent["baseline_mtime"].as_i64().expect("older FSKit host must receive integer baseline_mtime");
    assert!(sent_bm > 42, "fallback baseline_mtime must advance past 42, got {sent_bm}");
    let manifest: Value = serde_json::from_slice(&fs::read(repo.project_dir.join("layrfs2-project.json"))?)?;
    assert_eq!(manifest["lines"][0]["baselineMtime"], sent_bm, "manifest must record fallback baseline_mtime");

    // Also verify a modern FSKit host advertising `keep_baseline: true` whose `/_host/switch-base`
    // auto-advances `baseline_mtime` (e.g. symlink change) propagates its reply `baseline_mtime` into the manifest.
    let sock2 = fskit_sock_path(&repo.home, &repo.project);
    let listener2 = std::os::unix::net::UnixListener::bind(&sock2)?;
    let server2 = std::thread::spawn(move || {
        reply_json(
            listener2.accept().unwrap().0,
            "GET /_host/health ",
            serde_json::json!({ "partial_switch_base": true, "keep_baseline": true }),
        );
        reply_json(
            listener2.accept().unwrap().0,
            "POST /_host/switch-base ",
            serde_json::json!({ "ok": true, "baseline_mtime": 999_999_999 }),
        );
        let _ = std::fs::remove_file(&sock2);
    });
    assert!(matches!(
        host_try_switch_base(&repo.home, "p", "old", None, req.layer_heads.clone(), false, vec!["link".into()]),
        SwitchBaseStatus::Switched
    ));
    server2.join().unwrap();
    let manifest2: Value = serde_json::from_slice(&fs::read(repo.project_dir.join("layrfs2-project.json"))?)?;
    assert_eq!(manifest2["lines"][0]["baselineMtime"], 999_999_999, "manifest must record host-returned baseline_mtime");

    std::fs::remove_dir_all(&repo.home)?;
    Ok(())
}

#[test]
fn unix_host_control_rejects_non_loopback_tcp_and_recovers_after_accept_error() {
    let err = host_control_exchange("192.0.2.1:1", "GET", "/_host/health", &[]).expect_err("non-loopback addr must fail");
    assert!(err.to_string().contains("invalid control endpoint"), "unexpected error: {err:#}");

    // Verify `serve_control_loop` keeps accepting after an `Err` (e.g. rejected peer UID / EMFILE).
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        let dir = std::env::temp_dir().join(format!("layr-ctl-err-{}", uuid::Uuid::now_v7().simple()));
        fs::create_dir_all(&dir).unwrap();
        let state = Arc::new(VfsHostState::new(dir.clone()));
        let (tx, rx) = tokio::sync::oneshot::channel();
        let (c_stream, s_stream) = tokio::net::UnixStream::pair().unwrap();
        let mut s_opt = Some(s_stream);
        let mut step = 0usize;
        let srv = tokio::spawn(async move {
            serve_control_loop(state, rx, || {
                step += 1;
                let s = if step == 2 { s_opt.take() } else { None };
                async move {
                    if step == 1 {
                        Err(io::Error::new(io::ErrorKind::PermissionDenied, "peer UID mismatch"))
                    } else if let Some(stream) = s {
                        Ok(stream)
                    } else {
                        std::future::pending().await
                    }
                }
            })
            .await;
        });
        let mut std_client = c_stream.into_std().unwrap();
        std_client.set_nonblocking(false).unwrap();
        std_client.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let (code, _) = http1_exchange(&mut std_client, "GET", "/_host/health", None, &[], false).unwrap();
        assert_eq!(code, 200, "control loop must survive accept error and serve subsequent connections");
        let _ = tx.send(());
        let _ = srv.await;
        let _ = fs::remove_dir_all(&dir);
    });
}
