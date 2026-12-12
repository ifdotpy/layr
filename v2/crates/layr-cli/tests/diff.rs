//! Stable diff selectors through the CLI and the MCP adapter.
// # ci: macos overlayfs
use serde_json::{Value, json};
use std::fs;
use std::io::Write;
use std::process::{Command, Stdio};

#[test]
fn diff_hunks_match_the_exact_input_across_cli_and_mcp() {
    let home = std::env::temp_dir().join(format!("diff-{}", uuid::Uuid::now_v7()));
    let repo = layr_core::Repo::init(&home, "demo").unwrap();
    let root = home.join("projects/demo/lines/main");
    let cmd = |args: &[&str]| {
        let mut c = Command::new(env!("CARGO_BIN_EXE_layr"));
        c.current_dir(&root).arg("--home").arg(&home).args(args);
        c
    };
    let run = |args: &[&str]| {
        let out = cmd(args).output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap()
    };
    let mcp = |args: Value| {
        let req = json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
            "params":{"name":"layr_diff","arguments":args}});
        let mut child = cmd(&["mcp", "serve"]).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
        writeln!(child.stdin.take().unwrap(), "{req}").unwrap();
        let reply: Value = serde_json::from_slice(&child.wait_with_output().unwrap().stdout).unwrap();
        assert_ne!(reply["result"]["isError"], true, "{reply}");
        reply["result"]["content"][0]["text"].as_str().unwrap().to_string()
    };
    let contents = (0..20).map(|i| format!("line {i}\n")).collect::<String>();
    fs::write(root.join("a"), format!("-- a/header\n{contents}end")).unwrap();
    fs::write(root.join("old"), "rename\n").unwrap();
    run(&["snap", "-m", "base"]);
    fs::write(root.join("a"), format!("++ b/header\n{contents}changed")).unwrap();
    fs::rename(root.join("old"), root.join("new")).unwrap();
    fs::write(root.join("empty"), b"").unwrap();
    fs::write(root.join("bin"), [1, 0, 3]).unwrap();
    let compact = run(&["diff", "--compact"]);
    assert_eq!(compact, mcp(json!({"compact":true})));
    let id = compact.split_whitespace().nth(1).unwrap().strip_suffix(".N").unwrap();
    let full = run(&["diff", "--full", "--", "a"]);
    let one = run(&["diff", "--hunk", &format!("{id}.1")]);
    let two = mcp(json!({"hunk":format!("{id}.2")}));
    assert_eq!(one + two.strip_prefix("--- a/a\n+++ b/a\n").unwrap(), full);
    assert!(full.contains("No newline at end of file"));
    assert_eq!(run(&["diff", "--stat", "a"]), "a | +2 -2\n");
    let expected = run(&["diff", "--full"]);
    assert!(expected.contains("Binary files a/bin") && expected.contains("mode absent -> 100644"));
    assert!(expected.contains("a/old") && expected.contains("b/new"));
    fs::write(root.join("bin"), [2, 0, 3]).unwrap();
    let stale = cmd(&["diff", "--hunk", &format!("{id}.1")]).output().unwrap();
    assert!(!stale.status.success() && stale.stdout.is_empty());
    assert!(String::from_utf8_lossy(&stale.stderr).contains("stale"));
    fs::write(root.join("bin"), [1, 0, 3]).unwrap();
    run(&["snap", "-m", "update"]);
    let pair: Value = serde_json::from_str(&run(&["--json", "diff", "@^..@", "--full"])).unwrap();
    assert_eq!(pair["diff"], expected);
    assert_eq!(pair["files"], 5);
    assert_eq!(pair["truncated"], false);
    repo.create_private_layer("private", vec![".env".into()]).unwrap();
    fs::write(root.join(".env"), "SECRET").unwrap();
    assert_eq!(run(&["diff", "--layer", "main", "--compact", "--", ".env"]), "");
    assert!(run(&["diff", "--layer", "private"]).contains("SECRET"));
    for i in 0..21 { fs::write(root.join(format!("extra{i}")), "added").unwrap(); }
    assert_eq!(mcp(json!({})), run(&["diff", "--full"]));
    assert!(mcp(json!({"compact":true})).starts_with("hunk "));
    #[cfg(unix)] {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(root.join("bin"), fs::Permissions::from_mode(0o755)).unwrap();
        let mode = run(&["diff", "--full", "--", "bin"]);
        assert!(mode.contains("# mode 100644 -> 100755") && !mode.contains("differ"));
        assert!(!run(&["diff", "--compact", "--", "bin"]).contains(":bin"));
        fs::write(root.join("a"), "new").unwrap();
        fs::set_permissions(root.join("a"), fs::Permissions::from_mode(0o755)).unwrap();
        let change = run(&["diff", "--full", "--", "a"]);
        assert!(change.contains("# mode 100644 -> 100755") && change.contains("+new"));
    }
    fs::remove_dir_all(&home).unwrap();
}
