//! A live FSKit line lists every entry of a large directory with long names: with every
//! `getdirentries` buffer size, from any cookie on a fresh descriptor, through `std::fs::read_dir`
//! and through `fts` (`find`). `status` and `snap` read only the paths the host saw written, so a
//! file is never reported or committed as deleted because a listing missed it. Extended
//! attributes are native, so macOS writes no AppleDouble `._name` files into the line. The
//! overlap radar sees the dirty working files of every live sibling. A flushed write through a
//! shared mapping reaches Git, `status`, and `snap` while the mapping stays open, after `close(fd)`,
//! and after creating a new mapped file. The cost of read-only and writable open+close pairs is
//! measured against `stat` on the same volume and against APFS, confirming read-only opens stay
//! kernel-local with no XPC round-trip.
//!
//! Needs the LayrFS extension installed and enabled; skipped otherwise unless the test
//! configuration requires the `fskit` backend.
#![cfg(target_os = "macos")]

use std::collections::BTreeSet;
use std::ffi::CString;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::support::{layr_bin, sandbox_for};
use layr_testkit::{Backend, Cost, CostSnapshot, Sandbox, TestConfig};

struct Mount(PathBuf);

impl Drop for Mount {
    fn drop(&mut self) {
        let _ = Command::new("umount").arg(&self.0).status();
    }
}

/// Mount the project's FSKit volume, or skip when the extension is not usable here.
fn mount_project(sb: &Sandbox, project: &str) -> Option<Mount> {
    let mnt = sb.dir().join("mnt");
    fs::create_dir_all(&mnt).unwrap();
    let out = Command::new("mount")
        .args(["-F", "-t", "layrfs"])
        .arg(sb.home().join("projects").join(project))
        .arg(&mnt)
        .output()
        .unwrap();
    if out.status.success() {
        return Some(Mount(mnt));
    }
    let why = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(
        !TestConfig::current().requires_backend(Backend::FsKit),
        "the fskit backend is required but `mount -t layrfs` failed: {why}"
    );
    eprintln!("skipped (LayrFS extension unavailable: {why})");
    None
}

/// 297 names, many 150 to 243 bytes long: the shape of the directory where a stateful
/// readdir cursor dropped 13 entries with 8 KiB buffers.
fn long_names() -> Vec<String> {
    (0..297)
        .map(|i| {
            if i % 3 == 0 {
                let stem = format!("cat-{i:03}-{}", "forest-machine-can-load-trucks-process-logs-".repeat(1 + i % 5));
                format!("{}.webp", &stem[..stem.len().min(238)])
            } else {
                format!("cat-{i:03}.webp")
            }
        })
        .collect()
}

#[repr(C)]
struct Direntry64 {
    d_ino: u64,
    d_seekoff: u64,
    d_reclen: u16,
    d_namlen: u16,
    d_type: u8,
    d_name: [u8; 1024],
}

/// Every name `getdirentries64` returns for `dir` with buffers of `buf` bytes, after an optional
/// `lseek` to `start`, and the seek offset after each name.
fn getdirentries(dir: &Path, buf: usize, start: Option<u64>) -> Vec<(String, u64)> {
    let c = CString::new(dir.as_os_str().as_bytes()).unwrap();
    // SAFETY: plain syscalls on a descriptor this function owns; entries are parsed within the
    // byte count the kernel returned, using the kernel's own record lengths.
    unsafe {
        let fd = libc::open(c.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY);
        assert!(fd >= 0, "open {}", dir.display());
        if let Some(off) = start {
            assert_eq!(libc::lseek(fd, off as libc::off_t, libc::SEEK_SET), off as libc::off_t);
        }
        let mut bytes = vec![0u8; buf];
        let mut base: i64 = 0;
        let mut out = Vec::new();
        loop {
            // SYS_getdirentries64 = 344: the call libc `readdir` makes.
            let n = libc::syscall(344, fd, bytes.as_mut_ptr(), buf, &mut base as *mut i64);
            assert!(n >= 0, "getdirentries64 with {buf} bytes: {}", std::io::Error::last_os_error());
            if n == 0 {
                break;
            }
            let mut off = 0usize;
            while off < n as usize {
                let d = &*(bytes.as_ptr().add(off) as *const Direntry64);
                if d.d_reclen == 0 {
                    break;
                }
                let name = String::from_utf8_lossy(&d.d_name[..d.d_namlen as usize]).into_owned();
                if name != "." && name != ".." {
                    out.push((name, d.d_seekoff));
                }
                off += d.d_reclen as usize;
            }
        }
        libc::close(fd);
        out
    }
}

/// Whether the mounted extension tracks files open for writing. An older one makes every
/// `status` a full scan with a stated reason: skip, unless the fskit backend is required.
fn host_is_current(sb: &Sandbox, line: &Path) -> bool {
    let (v, _) = status(sb, line);
    let Some(reason) = v["full_scan_reason"].as_str().filter(|r| r.contains("does not track files open for writing")) else {
        return true;
    };
    assert!(
        !TestConfig::current().requires_backend(Backend::FsKit),
        "the fskit backend is required but the extension is too old: {reason}"
    );
    eprintln!("skipped (the installed LayrFS extension is older than this build: {reason})");
    false
}

fn status(sb: &Sandbox, dir: &Path) -> (serde_json::Value, CostSnapshot) {
    let (out, cost) = sb.layr(layr_bin(), Some(dir), ["--json", "status"]).measure().unwrap();
    (serde_json::from_str(&out.stdout).unwrap(), cost)
}

fn changes(v: &serde_json::Value) -> BTreeSet<(String, String)> {
    v["changes_by_layer"]
        .as_object()
        .unwrap()
        .values()
        .flat_map(|f| f.as_array().unwrap().iter())
        .map(|f| (f["path"].as_str().unwrap().to_owned(), f["kind"].as_str().unwrap().to_owned()))
        .collect()
}

#[test]
fn fskit_live_lines_list_everything_and_status_reads_only_dirty_files() {
    let sb = sandbox_for("fskit-live", Backend::FsKit);
    sb.layr(layr_bin(), None, ["init", "demo"]).ok().unwrap();
    let main = sb.home().join("projects/demo/lines/main");
    let names = long_names();
    fs::create_dir_all(main.join("big")).unwrap();
    for n in &names {
        fs::write(main.join("big").join(n), n.as_bytes()).unwrap();
    }
    fs::create_dir_all(main.join("src")).unwrap();
    for i in 0..300 {
        fs::write(main.join(format!("src/f{i}.rs")), format!("// {i}\n")).unwrap();
    }
    fs::write(main.join("README.md"), "base\n").unwrap();
    sb.layr(layr_bin(), Some(&main), ["snap", "-m", "base"]).ok().unwrap();
    let Some(mount) = mount_project(&sb, "demo") else { return };
    for line in ["live", "sib1", "sib2"] {
        sb.layr(layr_bin(), Some(&main), ["fork", line]).ok().unwrap();
    }
    let live = mount.0.join("lines/live");
    let repo = layr_core::Repo::open(sb.home(), "demo").unwrap();
    assert_eq!(repo.get_line("live").unwrap().unwrap().mount_kind, "fuse");

    // 1. Every listing path returns the whole directory.
    let want: BTreeSet<String> = names.iter().cloned().collect();
    let big = live.join("big");
    for buf in [2048, 4096, 6000, 8192, 9000, 16384, 65536] {
        let got: Vec<_> = getdirentries(&big, buf, None).into_iter().map(|(n, _)| n).collect();
        assert_eq!(got.len(), want.len(), "getdirentries64 with {buf}-byte buffers");
        assert_eq!(got.into_iter().collect::<BTreeSet<_>>(), want, "getdirentries64 with {buf}-byte buffers");
    }
    // A cookie resumes on a fresh descriptor: the file system keeps no cursor state.
    let full = getdirentries(&big, 8192, None);
    for i in [0, 1, 100, 159, 160, 285, 286, full.len() - 2] {
        let rest: Vec<_> = getdirentries(&big, 8192, Some(full[i].1)).into_iter().map(|(n, _)| n).collect();
        let expect: Vec<_> = full[i + 1..].iter().map(|(n, _)| n.clone()).collect();
        assert_eq!(rest, expect, "resume after entry {i}");
    }
    let std_names: BTreeSet<String> =
        fs::read_dir(&big).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
    assert_eq!(std_names, want, "std::fs::read_dir");
    let find = Command::new("find").arg(&big).args(["-mindepth", "1", "-maxdepth", "1"]).output().unwrap();
    let fts: BTreeSet<String> = String::from_utf8_lossy(&find.stdout)
        .lines()
        .map(|l| Path::new(l).file_name().unwrap().to_string_lossy().into_owned())
        .collect();
    assert_eq!(fts, want, "fts (find)");

    // 2. A clean live line reads nothing.
    if !host_is_current(&sb, &live) {
        return;
    }
    let (v, cost) = status(&sb, &live);
    assert!(changes(&v).is_empty(), "{v}");
    assert!(v["full_scan_reason"].is_null(), "{v}");
    assert_eq!((cost.get(Cost::FilesHashed), cost.get(Cost::FilesStat)), (0, 0));
    // The head tree comes from its flattened copy, not one object per directory.
    let (_, cost) = status(&sb, &live);
    assert_eq!((cost.get(Cost::FilesHashed), cost.get(Cost::FilesStat)), (0, 0));
    assert!(cost.get(Cost::ObjectReads) <= 8, "{cost:?}");
    // A new line's index trusts the host: Git checks no file until the host reports a write.
    let git = |args: &[&str]| {
        let out = Command::new("git").current_dir(&live).args(args).env("LAYR_HOME", sb.home()).output().unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap()
    };
    let tags = git(&["ls-files", "-f"]);
    assert!(
        tags.lines().all(|l| l.starts_with("h ")),
        "entries Git would check itself: {}",
        tags.lines().filter(|l| !l.starts_with("h ")).take(5).collect::<Vec<_>>().join(", ")
    );

    // 3. An extended attribute is native: no AppleDouble file appears, and it is not a change.
    let readme = CString::new(live.join("README.md").as_os_str().as_bytes()).unwrap();
    let attr = CString::new("dev.layr.test").unwrap();
    // SAFETY: valid NUL-terminated strings and a 3-byte value.
    let rc = unsafe { libc::setxattr(readme.as_ptr(), attr.as_ptr(), b"\x01\x02\x03".as_ptr().cast(), 3, 0, 0) };
    assert_eq!(rc, 0, "setxattr: {}", std::io::Error::last_os_error());
    let mut buf = [0u8; 8];
    // SAFETY: as above, with an 8-byte output buffer.
    let n = unsafe { libc::getxattr(readme.as_ptr(), attr.as_ptr(), buf.as_mut_ptr().cast(), buf.len(), 0, 0) };
    assert_eq!(n, 3, "getxattr: {}", std::io::Error::last_os_error());
    assert_eq!(&buf[..3], b"\x01\x02\x03");
    assert!(!live.join("._README.md").exists(), "AppleDouble sidecar written into the line");
    let (v, _) = status(&sb, &live);
    assert!(changes(&v).is_empty(), "an xattr is not a change: {v}");

    // 4. One edit reads one file, and snap commits only it.
    let mut f = fs::OpenOptions::new().append(true).open(live.join("README.md")).unwrap();
    std::io::Write::write_all(&mut f, b"live edit\n").unwrap();
    drop(f);
    let (v, cost) = status(&sb, &live);
    assert_eq!(changes(&v), BTreeSet::from([("README.md".to_owned(), "Modified".to_owned())]));
    assert_eq!((cost.get(Cost::FilesHashed), cost.get(Cost::FilesStat)), (1, 1));
    let (out, cost) = sb.layr(layr_bin(), Some(&live), ["snap", "-m", "edit"]).measure().unwrap();
    assert!(out.success, "{}", out.stderr);
    assert_eq!((cost.get(Cost::FilesHashed), cost.get(Cost::FilesStat)), (1, 1));
    let head = repo.get_line("live").unwrap().unwrap().layer_heads["main"].clone();
    let c = repo.get_commit(&head).unwrap().unwrap();
    let files: BTreeSet<String> = repo.read_commit_files(&c).unwrap().into_keys().collect();
    assert!(names.iter().all(|n| files.contains(&format!("big/{n}"))), "snap dropped a listed file");
    assert!(!files.iter().any(|p| p.rsplit('/').next().unwrap().starts_with("._")), "an AppleDouble file reached the commit");
    // Immediately after snap (before `git status`), Git still trusts every untouched entry with zero stat.
    let checked: Vec<_> = git(&["ls-files", "-f"]).lines().filter(|l| !l.starts_with("h ")).map(str::to_owned).collect();
    assert!(checked.iter().all(|l| l == "H README.md"), "{checked:?}");
    let untouched = format!("big/{}", names[0]);
    let debug = git(&["ls-files", "--debug", &untouched]);
    assert!(debug.contains("ctime: 0:0") && debug.contains("size: 0"), "snap forced stat/read of untouched file: {debug}");
    assert_eq!(git(&["status", "--porcelain"]), "");

    // 5. The radar sees the dirty working file of every live sibling, from the host alone.
    for sib in ["sib1", "sib2"] {
        fs::write(mount.0.join("lines").join(sib).join("README.md"), format!("{sib}\n")).unwrap();
    }
    let (out, cost) = sb.layr(layr_bin(), Some(&live), ["--json", "status", "README.md"]).measure().unwrap();
    let who: serde_json::Value = serde_json::from_str(&out.stdout).unwrap();
    let lines: BTreeSet<&str> = who["matches"].as_array().unwrap().iter().map(|m| m["line"].as_str().unwrap()).collect();
    assert_eq!(lines, BTreeSet::from(["sib1", "sib2"]), "{who}");
    assert!(who["uncovered_lines"].as_array().is_none_or(Vec::is_empty), "{who}");
    assert_eq!((cost.get(Cost::FilesHashed), cost.get(Cost::FilesStat)), (0, 0));
    // `status` of a dirty line reads every sibling's dirty set in one request (`/_host/live-dirty`).
    fs::write(live.join("README.md"), "live again\n").unwrap();
    let (v, cost) = status(&sb, &live);
    assert_eq!(v["overlaps"]["README.md"], serde_json::json!(["sib1", "sib2"]), "{v}");
    assert!(v["uncovered_lines"].as_array().is_none_or(Vec::is_empty), "{v}");
    assert_eq!((cost.get(Cost::FilesHashed), cost.get(Cost::FilesStat)), (1, 1));
}

/// A shared writable mapping of `path`, `len` bytes long, and its descriptor.
struct Mapping {
    fd: libc::c_int,
    ptr: *mut u8,
    len: usize,
}

impl Mapping {
    fn new(path: &Path, len: usize) -> Self {
        Self::map(fs::OpenOptions::new().read(true).write(true).open(path).unwrap(), len)
    }
    fn map(file: fs::File, len: usize) -> Self {
        use std::os::fd::{AsRawFd, IntoRawFd};
        // SAFETY: a shared mapping of a file at least len bytes long. Keep its descriptor
        // until close_fd so the test can close it independently of the mapping.
        unsafe {
            let ptr =
                libc::mmap(std::ptr::null_mut(), len, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_SHARED, file.as_raw_fd(), 0);
            assert_ne!(ptr, libc::MAP_FAILED, "mmap: {}", std::io::Error::last_os_error());
            Mapping { fd: file.into_raw_fd(), ptr: ptr.cast(), len }
        }
    }
    fn write_and_sync(&self, bytes: &[u8]) {
        assert!(bytes.len() <= self.len);
        // SAFETY: within the mapping; MS_SYNC flushes dirty pages through the FSKit write handler.
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), self.ptr, bytes.len());
            assert_eq!(libc::msync(self.ptr.cast(), self.len, libc::MS_SYNC), 0, "msync: {}", std::io::Error::last_os_error());
        }
    }
    fn close_fd(&mut self) {
        // SAFETY: the descriptor this mapping opened, closed once.
        if self.fd >= 0 {
            assert_eq!(unsafe { libc::close(self.fd) }, 0);
            self.fd = -1;
        }
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        self.close_fd();
        // SAFETY: the mapping made in `new`, unmapped once.
        unsafe { libc::munmap(self.ptr.cast(), self.len) };
    }
}

#[test]
fn fskit_flushed_mapped_writes_reach_git_status_and_snap() {
    let sb = sandbox_for("fskit-mmap", Backend::FsKit);
    sb.layr(layr_bin(), None, ["init", "demo"]).ok().unwrap();
    let main = sb.home().join("projects/demo/lines/main");
    let len = 32;
    for name in ["a", "b", "c"] {
        fs::write(main.join(name), vec![b'.'; len]).unwrap();
    }
    sb.layr(layr_bin(), Some(&main), ["snap", "-m", "base"]).ok().unwrap();
    let Some(mount) = mount_project(&sb, "demo") else { return };
    sb.layr(layr_bin(), Some(&main), ["fork", "live"]).ok().unwrap();
    let live = mount.0.join("lines/live");
    if !host_is_current(&sb, &live) {
        return;
    }
    let repo = layr_core::Repo::open(sb.home(), "demo").unwrap();
    let git = |args: &[&str]| {
        let out = Command::new("git").current_dir(&live).args(args).env("LAYR_HOME", sb.home()).output().unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap()
    };
    let fsmonitor = |token: &str| sb.layr(layr_bin(), Some(&live), ["git", "fsmonitor", "2", token]).ok().unwrap().stdout;
    // Every write keeps the size: Git cannot tell the file changed from its size alone.
    let check = |name: &str, bytes: &[u8], tok: &str, step: &str| {
        let answer = fsmonitor(tok);
        let paths: Vec<_> = answer.split('\0').skip(1).collect();
        assert!(paths.contains(&name) && !paths.contains(&"/"), "fsmonitor missed {name} ({step}): {answer:?}");
        let (v, _) = status(&sb, &live);
        assert_eq!(changes(&v), BTreeSet::from([(name.to_owned(), "Modified".to_owned())]), "layr status, {step}: {v}");
        assert_eq!(git(&["status", "--porcelain"]), format!(" M {name}\n"), "git status, {step}");
        let out = sb.layr(layr_bin(), Some(&live), ["snap", "-m", step]).ok().unwrap();
        assert!(out.success, "{}", out.stderr);
        let head = repo.get_line("live").unwrap().unwrap().layer_heads["main"].clone();
        let c = repo.get_commit(&head).unwrap().unwrap();
        let files = repo.read_commit_files(&c).unwrap();
        assert_eq!(files[name].bytes, bytes, "snap, {step}");
        assert_eq!(git(&["status", "--porcelain"]), "", "git status after snap, {step}");
    };
    assert_eq!(git(&["status", "--porcelain"]), "");

    // 1. Written and flushed through a shared mapping while the descriptor stays open.
    let edit = |c: u8| {
        let mut v = vec![b'.'; len];
        v[..8].fill(c);
        v
    };
    let m = Mapping::new(&live.join("a"), len);
    let tok = fsmonitor("0").split_once('\0').unwrap().0.to_owned();
    assert_eq!(git(&["status", "--porcelain"]), "");
    m.write_and_sync(&edit(b'1'));
    check("a", &edit(b'1'), &tok, "mapping open");
    // The file stays open across the snap; a second flushed write after it is not lost either.
    let tok = fsmonitor("0").split_once('\0').unwrap().0.to_owned();
    m.write_and_sync(&edit(b'2'));
    check("a", &edit(b'2'), &tok, "write after a snap, mapping still open");
    drop(m);

    // 2. Written and flushed after close(fd), with the mapping still active.
    let mut m = Mapping::new(&live.join("b"), len);
    m.close_fd();
    let tok = fsmonitor("0").split_once('\0').unwrap().0.to_owned();
    assert_eq!(git(&["status", "--porcelain"]), "");
    m.write_and_sync(&edit(b'3'));
    check("b", &edit(b'3'), &tok, "write after close(fd)");
    drop(m);

    // 3. O_CREAT | O_EXCL | O_RDWR mapped and flushed after an initial snap.
    let file = fs::OpenOptions::new().read(true).write(true).create_new(true).open(live.join("d")).unwrap();
    file.set_len(len as u64).unwrap();
    let m = Mapping::map(file, len);
    sb.layr(layr_bin(), Some(&live), ["snap", "-m", "create d"]).ok().unwrap();
    let tok = fsmonitor("0").split_once('\0').unwrap().0.to_owned();
    assert_eq!(git(&["status", "--porcelain"]), "");
    m.write_and_sync(&edit(b'5'));
    check("d", &edit(b'5'), &tok, "newly created mapping");
}

/// Median nanoseconds of `op` over `n` runs, after a warm-up run.
fn median_ns(n: usize, mut op: impl FnMut()) -> u64 {
    op();
    let mut t: Vec<u64> = (0..n)
        .map(|_| {
            let s = std::time::Instant::now();
            op();
            s.elapsed().as_nanos() as u64
        })
        .collect();
    t.sort_unstable();
    t[n / 2]
}

/// stat, read-only open and close, and open for writing and close, in nanoseconds.
fn open_close_costs(file: &Path, n: usize) -> [u64; 3] {
    let c = &CString::new(file.as_os_str().as_bytes()).unwrap();
    // SAFETY: plain syscalls on a valid path; every descriptor opened is closed.
    let open_close = |flags| {
        move || unsafe {
            let fd = libc::open(c.as_ptr(), flags);
            assert!(fd >= 0, "open: {}", std::io::Error::last_os_error());
            libc::close(fd);
        }
    };
    let stat = || {
        fs::metadata(file).unwrap();
    };
    [median_ns(n, stat), median_ns(n, open_close(libc::O_RDONLY)), median_ns(n, open_close(libc::O_RDWR))]
}

#[test]
fn fskit_open_close_cost() {
    let sb = sandbox_for("fskit-open-cost", Backend::FsKit);
    sb.layr(layr_bin(), None, ["init", "demo"]).ok().unwrap();
    let main = sb.home().join("projects/demo/lines/main");
    fs::write(main.join("a"), "a\n").unwrap();
    sb.layr(layr_bin(), Some(&main), ["snap", "-m", "base"]).ok().unwrap();
    let Some(mount) = mount_project(&sb, "demo") else { return };
    sb.layr(layr_bin(), Some(&main), ["fork", "live"]).ok().unwrap();
    let n = 2000;
    let apfs = open_close_costs(&main.join("a"), n);
    let layrfs = open_close_costs(&mount.0.join("lines/live/a"), n);
    let us = |ns: u64| ns as f64 / 1000.0;
    for (fs_name, [stat, ro, rw]) in [("APFS", apfs), ("LayrFS", layrfs)] {
        eprintln!(
            "{fs_name:>6}: stat {:.1} us, open+close read-only {:.1} us, open+close for writing {:.1} us (median of {n})",
            us(stat),
            us(ro),
            us(rw)
        );
    }
    // Read-only open+close must stay kernel-local (no OpenCloseHandler XPC round-trip).
    assert!(layrfs[1] < apfs[1].max(1) * 5, "read-only open+close regressed: LayrFS {} ns vs APFS {} ns", layrfs[1], apfs[1]);
    // Fails only when an open for writing leaves state behind that makes the next one slower.
    let again = open_close_costs(&mount.0.join("lines/live/a"), n);
    assert!(again[2] < layrfs[2].max(1) * 10, "opens for writing get slower: {} ns then {} ns", layrfs[2], again[2]);
}
