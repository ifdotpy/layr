use std::fs;

use crate::support::{RepoFixture, layr_bin, sandbox};

/// `layr fork ls` and `layr line new ls` point to `layr ls`. Fork options without a name or next to `--list` are refused instead of ignored. None creates a line.
#[test]
fn fork_refuses_list_words_and_options_without_a_name() {
    let fx = RepoFixture::init("fork-names", "app");
    let refused = |args: &[&str], why: &str| {
        let err = fx.layr(&fx.main, args.iter().copied()).fails().unwrap().stderr;
        assert!(err.contains(why), "{args:?}: {err}");
    };
    for word in ["ls", "list", "lines"] {
        for verb in [&["fork"][..], &["line", "new"], &["line", "fork"]] {
            refused(&[verb, &[word]].concat(), "use `layr ls` to list workspaces");
        }
    }
    let dir = fx.sb.dir().join("attached");
    let dir = dir.to_str().unwrap();
    for opts in [
        &["--attach", dir][..],
        &["--from", "@"],
        &["--mount", "all"],
        &["--no-private"],
        &["--read-only"],
        &["--allow-write", "src/**"],
    ] {
        refused(&[&["fork"], opts].concat(), "fork options require a workspace name");
        refused(&[&["fork", "--list"], opts].concat(), "--list cannot be combined");
    }
    for opts in [
        &["--from-state", "s"][..],
        &["--tree-id", "t"],
        &["--s3", "s3://b"],
        &["--workspace", "."],
        &["--extra-lower", "x"],
        &["--skip-git-mtime-sync"],
        &["--mode", "native"],
    ] {
        refused(&[&["fork"], opts].concat(), "require --pod-id");
        refused(&[&["fork", "--list"], opts].concat(), "--list cannot be combined");
    }
    for opts in [&["--remote", "r"][..], &["--mount-crash"]] {
        refused(&[&["fork"], opts].concat(), "require --pod-id or --from crash:<id>");
        refused(&[&["fork", "--list"], opts].concat(), "--list cannot be combined");
    }
    refused(&["fork", "feat", "--pod-id", "p"], "cannot be combined with local workspace options");
    for opts in [["--from-line", "main"], ["--pod-id", "p"]] {
        refused(&[&["fork", "--list"], &opts[..]].concat(), "--list cannot be combined");
    }
    // The name of a crash restore is a folder, so any word goes: this one fails only because the snapshot does not exist.
    let crash = fx.layr(&fx.main, ["fork", "list", "--from", "crash:0123456789"]).fails().unwrap().stderr;
    assert!(!crash.contains("workspace name"), "{crash}");
    let mcp = |arguments: serde_json::Value| {
        let call = serde_json::json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": { "name": "layr_fork", "arguments": arguments } });
        fx.layr(&fx.main, ["mcp", "serve"]).stdin(format!("{call}\n")).ok().unwrap().stdout
    };
    assert!(mcp(serde_json::json!({ "from": "@" })).contains("fork options require a workspace name"));
    assert!(mcp(serde_json::json!({ "name": "ls" })).contains("use `layr ls`"));
    for args in [serde_json::json!({ "from": "crash:x" }), serde_json::json!({ "name": "a", "from": "crash:x" })] {
        assert!(mcp(args).contains("creates local workspaces only"));
    }
    assert!(mcp(serde_json::json!({ "name": "a", "pod_id": "p" })).contains("unknown parameter `pod_id`"));
    let list = fx.layr(&fx.main, ["fork"]).ok().unwrap().stdout;
    assert_eq!(list.lines().count(), 1, "only main exists: {list}");
}

/// `--attach` onto a folder with files names `layr new --from-git`, which imports an existing checkout.
#[test]
fn attach_onto_an_existing_checkout_points_to_the_git_import() {
    let fx = RepoFixture::init("attach-checkout", "app");
    let dir = fx.sb.dir().join("checkout");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("keep.txt"), "keep\n").unwrap();
    let err = fx.layr(&fx.main, ["fork", "a", "--attach", dir.to_str().unwrap()]).fails().unwrap().stderr;
    assert!(err.contains("non-empty directory") && err.contains("layr new --from-git <dir>"), "{err}");
    assert_eq!(fs::read_to_string(dir.join("keep.txt")).unwrap(), "keep\n");
}

/// `layr run --work` and `--compare REV` outside a line refuse instead of running the files of `main`; `-l` names the line, in the foreground and with `--bg`, and must exist.
#[test]
fn run_work_needs_a_line() {
    let fx = RepoFixture::init("run-work-line", "app");
    fs::write(fx.main.join("a.txt"), "a\n").unwrap();
    fx.layr(&fx.main, ["snap", "-m", "base"]).ok().unwrap();
    let project_dir = fx.main.join("../..").canonicalize().unwrap();
    for flags in [&["--work"][..], &["--work", "--bg"], &["--compare", "HEAD"], &["--minimize", "error"]] {
        let run = [&["run"], flags, &["--", "true"]].concat();
        let err = fx.layr(&project_dir, run.iter().copied()).fails().unwrap().stderr;
        assert!(err.contains("not inside a line") && err.contains("-l <line>"), "{flags:?}: {err}");
        let err = fx.layr(&project_dir, [&["-l", "nosuch"], &run[..]].concat()).fails().unwrap().stderr;
        assert!(err.contains("line 'nosuch' not found"), "{flags:?}: {err}");
    }
    fx.layr(&project_dir, ["-l", "main", "run", "--work", "--", "true"]).ok().unwrap();
    fx.layr(&fx.main, ["run", "--work", "--", "true"]).ok().unwrap();
}

/// Outside every project the error names the projects of the home, and `layr sys version` answers without one, with a link to its release notes.
#[test]
fn no_project_error_names_projects_and_version_needs_none() {
    let sb = sandbox("no-project");
    let layr = |args: &[&str]| sb.layr(layr_bin(), Some(sb.dir()), args.iter().copied());
    for name in ["one", "two"] {
        layr(&["new", name]).ok().unwrap();
    }
    let err = layr(&["status"]).fails().unwrap().stderr;
    assert!(err.contains("pass --project <name>") && err.contains("(available projects: one, two)"), "{err}");
    let version = env!("CARGO_PKG_VERSION");
    let out = layr(&["sys", "version"]).ok().unwrap().stdout;
    assert!(out.starts_with(&format!("layr version {version} ")), "{out}");
    assert!(out.contains(&format!("https://github.com/ifdotpy/layr/releases/tag/v{version}")), "{out}");
    let json = layr(&["sys", "version", "--json"]).ok().unwrap().json_value().unwrap();
    assert!(json["version"] == version && json.as_object().unwrap().len() == 4, "{json}");
}

/// `layr help <alias>` and `<group> help <alias>` show the help of the command that the alias runs.
#[test]
fn help_accepts_legacy_aliases() {
    let sb = sandbox("help-aliases");
    let help = |args: &[&str]| sb.layr(layr_bin(), Some(sb.dir()), args.iter().copied()).ok().unwrap().stdout;
    for (alias, command) in [
        (&["help", "comment"][..], &["help", "review", "comment"][..]),
        (&["help", "screenshot"], &["help", "review", "attach"]),
        (&["help", "peer", "join"], &["help", "trust", "join"]),
        (&["peer", "help", "list"], &["help", "trust", "peers"]),
        (&["help", "ls"], &["help", "fork"]),
        (&["help", "op", "log"], &["help", "undo"]),
    ] {
        let text = help(alias);
        assert!(text.contains("Usage: ") && text == help(command), "{alias:?}: {text}");
    }
}
