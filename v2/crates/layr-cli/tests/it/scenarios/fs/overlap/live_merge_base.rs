use std::fs;
use crate::support::{assert_ok, run_layr, tmp_dir};

#[test]
fn status_rechecks_live_paths_and_tracks_the_current_merge_base() {
    let home = tmp_dir("overlap");
    let dir = |name: &str| home.join("projects/app/lines").join(name);
    let run = |line: &str, args: &[&str]| assert_ok(&run_layr(&home, Some(&dir(line)), args), "overlap");
    let json = |line: &str, args: &[&str]| serde_json::from_str::<serde_json::Value>(&run(line, args)).unwrap();
    assert_ok(&run_layr(&home, None, &["new", "app"]), "new");
    fs::write(dir("main/x"), "base").unwrap();
    run("main", &["snap", "-m", "base"]);
    for line in ["viewer", "a"] { run("main", &["fork", line]); }
    fs::write(dir("viewer/x"), "viewer").unwrap();
    fs::write(dir("a/x"), "live").unwrap();
    assert!(run("viewer", &["status"]).contains("also dirty in: a"));
    run("a", &["status"]);
    fs::write(dir("a/x"), "base").unwrap();
    assert_eq!(json("viewer", &["--json", "status"])["overlaps"], serde_json::json!({}));
    fs::write(dir("a/x"), "saved").unwrap();
    run("a", &["snap", "-m", "edit"]);
    run("a", &["fork", "stack", "--from", "a"]);
    fs::write(dir("stack/y"), "independent").unwrap();
    run("stack", &["snap", "-m", "more"]);
    let status = run("viewer", &["status"]);
    assert!(status.contains("unlanded in: a, stack") && !status.contains("also dirty in"));
    run("a", &["land"]);
    assert_eq!(json("stack", &["--json", "status"])["unlanded_paths"], serde_json::json!(["y"]));
    assert_eq!(json("viewer", &["--json", "status"])["overlaps"], serde_json::json!({}));
    assert_eq!(json("viewer", &["--json", "status", "x"])["matches"], serde_json::json!([]));
    let lines = json("viewer", &["--json", "line", "list"]);
    let stack = lines.as_array().unwrap().iter().find(|row| row["name"] == "stack").unwrap();
    assert_eq!(stack["unlanded_paths"], serde_json::json!(["y"]));

    fs::write(dir("stack/.gitignore"), "extra\n").unwrap();
    for line in ["viewer", "stack"] { fs::write(dir(line).join("extra"), "untracked").unwrap(); }
    assert_eq!(json("viewer", &["--json", "status", "extra"])["matches"], serde_json::json!([]));
    assert_eq!(json("viewer", &["--json", "status"])["overlaps"], serde_json::json!({}));
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(dir("main/x"), dir("main/link")).unwrap();
        run("main", &["snap", "-m", "tracked absolute link"]);
        run("main", &["fork", "copy", "--from-line", "main"]);
        assert_eq!(fs::read_link(dir("copy/link")).unwrap(), dir("main/x"));
    }
    fs::write(dir("main/layr.toml"), "[caches.bad]\npath='../invalid'\nadapter='none'\n").unwrap();
    run("main", &["snap", "-m", "invalid cache"]);
    assert!(!run_layr(&home, Some(&dir("main")), &["--json", "fork", "retry"]).status.success());
    assert!(!dir("retry").exists());
    fs::remove_file(dir("main/layr.toml")).unwrap();
    run("main", &["snap", "-m", "remove invalid cache"]);
    run("main", &["fork", "retry"]);
    fs::remove_dir_all(home).unwrap();
}
