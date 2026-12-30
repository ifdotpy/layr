use crate::support::{assert_ok, layr_bin, layr_ok, tmp_dir};
use std::fs;
use std::process::Command;

#[cfg(unix)]
#[test]
fn closed_stdout_is_normal_for_text_and_json() {
    use std::{os::fd::OwnedFd, os::unix::net::UnixStream, process::Stdio};
    let home = tmp_dir("pipe");
    layr_ok(&home, None, &["new", "app"]);
    for format in [None, Some("--json")] {
        let (reader, writer) = UnixStream::pair().unwrap();
        drop(reader);
        let out = Command::new(layr_bin())
            .arg("--home")
            .arg(&home)
            .args(["-p", "app", "line", "list"])
            .args(format)
            .stdout(Stdio::from(OwnedFd::from(writer)))
            .output()
            .unwrap();
        assert_ok(&out, "closed stdout");
        assert!(out.stderr.is_empty());
    }
    fs::remove_dir_all(home).unwrap();
}
