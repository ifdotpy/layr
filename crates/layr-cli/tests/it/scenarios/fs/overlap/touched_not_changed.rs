//! A sibling is "also dirty" only for paths that differ from its own head, not for paths it merely touched.
// # ci: macos overlayfs
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

use layr_testkit::Caps;
use serde_json::{Value, json};

use crate::support::{Backend, Host, Sandbox, layr_bin, sandbox_for};

/// Fields drop in order: the host unmounts the lines before the sandbox removes them.
struct Lines {
    _host: Option<Host>,
    sb: Sandbox,
}

impl Lines {
    /// Project `app` with `x`, `y` and `z` saved on main, and the lines `viewer` and `sib`.
    fn new(label: &str, backend: Backend) -> Self {
        let sb = sandbox_for(label, backend);
        let host = Host::for_backend(&sb, backend);
        let lines = Self { _host: host, sb };
        lines.run(None, &["new", "app"]);
        for (path, body) in [("x", "x\n"), ("y", "y\n"), ("z", "z\n")] {
            fs::write(lines.dir("main").join(path), body).unwrap();
        }
        lines.run(Some("main"), &["snap", "-m", "base"]);
        for line in ["viewer", "sib"] {
            lines.run(Some("main"), &["line", "new", line]);
        }
        let kinds = lines
            .json("main", &["--json", "line", "list"])
            .as_array()
            .unwrap()
            .iter()
            .filter(|l| l["name"] != "main")
            .map(|l| l["mount_kind"].clone())
            .collect::<Vec<_>>();
        let kind = if backend.caps().contains(Caps::NEEDS_DAEMON) { "fuse" } else { "native" };
        assert_eq!(kinds, [kind, kind]);
        lines
    }

    fn dir(&self, line: &str) -> PathBuf {
        self.sb.home().join("projects/app/lines").join(line)
    }

    fn run(&self, line: Option<&str>, args: &[&str]) -> String {
        self.sb.layr(layr_bin(), line.map(|l| self.dir(l)).as_deref(), args).ok().unwrap().stdout
    }

    fn json(&self, line: &str, args: &[&str]) -> Value {
        serde_json::from_str(&self.run(Some(line), args)).unwrap()
    }

    /// `viewer`'s status and `status <path>` reports, which must agree.
    fn radar(&self, path: &str) -> (Value, Value) {
        (self.json("viewer", &["--json", "status"]), self.json("viewer", &["--json", "status", path]))
    }
}

/// Sibling `sib` rewrites `x` with the same bytes and sets the same mode on `y`, then saves an
/// unrelated file. `viewer` edits `x` and `y` and must not see `sib` until `sib` really edits `x`.
fn touched_paths_are_not_overlaps(backend: Backend) {
    let l = Lines::new("touched", backend);
    fs::write(l.dir("viewer/x"), "viewer x\n").unwrap();
    fs::write(l.dir("viewer/y"), "viewer y\n").unwrap();

    fs::write(l.dir("sib/x"), "x\n").unwrap();
    let mode = fs::metadata(l.dir("sib/y")).unwrap().permissions().mode();
    fs::set_permissions(l.dir("sib/y"), fs::Permissions::from_mode(mode)).unwrap();
    assert_eq!(l.json("sib", &["--json", "status"])["changes_by_layer"], json!({}));
    let (status, who) = l.radar("x");
    assert_eq!((&status["overlaps"], &status["uncovered_lines"]), (&json!({}), &Value::Null));
    assert_eq!((&who["matches"], &who["uncovered_lines"]), (&json!([]), &Value::Null));

    fs::write(l.dir("sib/z"), "saved z\n").unwrap();
    l.run(Some("sib"), &["snap", "-m", "unrelated"]);
    assert_eq!(l.radar("x").0["overlaps"], json!({}));

    fs::write(l.dir("sib/x"), "sib x\n").unwrap();
    let human = l.run(Some("viewer"), &["status"]);
    assert!(human.contains("~ x  also dirty in: sib") && !human.contains("~ y "), "{human}");
    let (status, who) = l.radar("x");
    assert_eq!((&status["overlaps"], &status["uncovered_lines"]), (&json!({ "x": ["sib"] }), &Value::Null));
    let source = if backend.caps().contains(Caps::NEEDS_DAEMON) { "live" } else { "working_tree" };
    assert_eq!(who["matches"], json!([{ "line": "sib", "source": source }]));
    #[cfg(target_os = "linux")]
    if backend.caps().contains(Caps::NEEDS_DAEMON) {
        use std::io::{Read, Write};
        let raw = fs::read_to_string(l.sb.home().join("host.json")).expect("host.json");
        let st: Value = serde_json::from_str(&raw).expect("host-state json");
        let addr = st["control_addr"].as_str().expect("control_addr");
        let req = |path: &str| {
            let mut s = std::os::unix::net::UnixStream::connect(addr).unwrap();
            write!(s, "GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n").unwrap();
            let mut buf = String::new();
            s.read_to_string(&mut buf).unwrap();
            buf
        };
        let ok_resp = req("/_host/overlaps?project=app&line=viewer");
        assert!(ok_resp.starts_with("HTTP/1.1 200"), "{ok_resp}");
        let body: Value = serde_json::from_str(ok_resp.split("\r\n\r\n").nth(1).unwrap()).unwrap();
        assert_eq!(body["overlaps"]["x"], json!(["sib"]), "{body}");
        assert!(req("/_host/overlaps?project=app").starts_with("HTTP/1.1 400"));
    }
}

layr_testkit::backends!(touched_paths_are_not_overlaps, [plain, btrfs, overlayfs, fuse, apfs], touched_paths_are_not_overlaps);

/// A sibling file that cannot be read is unverified coverage, not a change, and does not hide the
/// sibling's saved work on that path. LayrFS does not enforce mode bits for the owner, so only
/// native lines can produce the read error.
fn unreadable_sibling_file_is_uncovered(backend: Backend) {
    let l = Lines::new("unreadable", backend);
    fs::write(l.dir("viewer/y"), "viewer y\n").unwrap();
    let unreadable = |l: &Lines| {
        fs::set_permissions(l.dir("sib/y"), fs::Permissions::from_mode(0o000)).unwrap();
        let radar = l.radar("y");
        fs::set_permissions(l.dir("sib/y"), fs::Permissions::from_mode(0o644)).unwrap();
        radar
    };
    let (status, who) = unreadable(&l);
    assert_eq!((&status["overlaps"], &status["uncovered_lines"]), (&json!({}), &json!(["sib"])));
    assert_eq!((&who["matches"], &who["uncovered_lines"]), (&json!([]), &json!(["sib"])));

    fs::write(l.dir("sib/y"), "saved y\n").unwrap();
    l.run(Some("sib"), &["snap", "-m", "saved y"]);
    let (status, who) = unreadable(&l);
    assert_eq!((&status["overlaps"], &status["uncovered_lines"]), (&json!({ "y": ["sib"] }), &json!(["sib"])));
    assert_eq!(status["unlanded_overlaps"], json!({ "y": ["sib"] }));
    assert_eq!((&who["matches"], &who["uncovered_lines"]), (&json!([{ "line": "sib", "source": "unlanded" }]), &json!(["sib"])));
}

layr_testkit::backends!(
    unreadable_sibling_file_is_uncovered,
    [plain, btrfs, overlayfs, apfs],
    unreadable_sibling_file_is_uncovered
);

/// The host still reports `sib` live, but its directory is no longer mounted. The radar must not
/// read the empty directory as deletions of tracked files or as missing additions.
fn unmounted_live_sibling_is_uncovered(backend: Backend) {
    let l = Lines::new("unmounted", backend);
    for path in ["x", "a"] {
        fs::write(l.dir("viewer").join(path), "viewer\n").unwrap();
    }
    fs::write(l.dir("sib/x"), "x\n").unwrap();
    fs::write(l.dir("sib/a"), "sib a\n").unwrap();
    let unmount = |tool: &str| std::process::Command::new(tool).arg("-u").arg(l.dir("sib")).status();
    let status = match unmount("fusermount3") {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => unmount("fusermount"),
        status => status,
    };
    assert!(status.unwrap().success());
    assert!(l.dir("sib").is_dir());
    for path in ["x", "a"] {
        let (status, who) = l.radar(path);
        assert_eq!((&status["overlaps"], &status["uncovered_lines"]), (&json!({}), &json!(["sib"])));
        assert_eq!((&who["matches"], &who["uncovered_lines"]), (&json!([]), &json!(["sib"])));
    }
}

layr_testkit::backends!(unmounted_live_sibling_is_uncovered, [fuse], unmounted_live_sibling_is_uncovered);
