use std::fs;
use std::process::Command;
use crate::support::{assert_ok, layr_bin, run_layr, tmp_dir};

#[test]
fn e2e_v23_unified_cli_surface_and_legacy_aliases() {
    let home = tmp_dir("v23-surface");

    // 1. `--help` exposes ONLY the clean unified v2.3 commands and hides legacy v2 aliases.
    let help = assert_ok(&run_layr(&home, None, &["--help"]), "layr --help");
    for expected in [
        "  new ",
        "  fork ",
        "  close ",
        "  snap ",
        "  status ",
        "  diff ",
        "  log ",
        "  undo ",
        "  run ",
        "  layer ",
        "  review ",
        "  land ",
        "  release ",
        "  pull ",
        "  push ",
        "  trust ",
        "  daemon ",
        "  sys ",
        "  git ",
        "  mcp ",
    ] {
        assert!(help.contains(expected), "missing v2.3 command `{expected}` in --help:\n{help}");
    }
    for hidden in [
        "  commit ",
        "  line ",
        "  merge ",
        "  cache ",
        "  peer ",
        "  host ",
        "  node ",
        "  debug ",
        "  change ",
        "  queue ",
        "  protect ",
    ] {
        assert!(!help.contains(hidden), "legacy command `{hidden}` should be hidden from --help:\n{help}");
    }

    // 2. Project init (`layr new`), code snapshot (`layr snap "msg"`), and workspace lifecycle (`fork` / `close`).
    assert_ok(&run_layr(&home, None, &["new", "surface"]), "layr new surface");
    let main_dir = home.join("projects/surface/lines/main");
    fs::write(
        main_dir.join("layr.toml"),
        "[caches.target]\npath = \"target\"\nadapter = \"cargo\"\n\n[checks.ok]\ncommand = \"true\"\n",
    )
    .unwrap();
    fs::write(main_dir.join("hello.txt"), "v1\n").unwrap();
    assert_ok(&run_layr(&home, Some(&main_dir), &["snap", "initial v2.3 snap"]), "layr snap initial");

    let head_before_artifact = assert_ok(
        &run_layr(&home, Some(&main_dir), &["git", "rev-parse", "@"]),
        "layr git rev-parse @",
    )
    .trim()
    .to_string();

    // 3. Artifact snapshot (`layr snap --artifact target`) MUST NOT move HEAD.
    fs::create_dir_all(main_dir.join("target/debug")).unwrap();
    fs::write(main_dir.join("target/debug/out.rlib"), "fake-rlib").unwrap();
    let art_out = assert_ok(
        &run_layr(&home, Some(&main_dir), &["snap", "--artifact", "target", "--format", "tree"]),
        "layr snap --artifact target",
    );
    assert!(art_out.contains("Saved cache 'target'"), "unexpected artifact snap output: {art_out}");
    let head_after_artifact = assert_ok(
        &run_layr(&home, Some(&main_dir), &["git", "rev-parse", "@"]),
        "layr git rev-parse @ after artifact",
    )
    .trim()
    .to_string();
    assert_eq!(head_before_artifact, head_after_artifact, "--artifact must never advance HEAD");

    // 4. `layr fork` (create + list), `layr run check:ok`, `layr review`, `layr land`, `layr close`.
    assert_ok(&run_layr(&home, Some(&main_dir), &["fork", "agent-1"]), "layr fork agent-1");
    let fork_list = assert_ok(&run_layr(&home, Some(&main_dir), &["fork"]), "layr fork list");
    assert!(fork_list.contains("agent-1") && fork_list.contains("main"), "fork list: {fork_list}");

    let a1_dir = home.join("projects/surface/lines/agent-1");
    fs::write(a1_dir.join("feature.txt"), "from agent-1\n").unwrap();
    assert_ok(&run_layr(&home, Some(&a1_dir), &["snap", "--checkpoint", "-m", "wip"]), "layr snap --checkpoint");
    let cps = assert_ok(&run_layr(&home, Some(&a1_dir), &["undo", "--checkpoints"]), "layr undo --checkpoints");
    assert!(cps.contains("wip"), "checkpoints output: {cps}");

    assert_ok(&run_layr(&home, Some(&a1_dir), &["snap", "add feature"]), "layr snap add feature");
    assert_ok(&run_layr(&home, Some(&a1_dir), &["run", "check:ok"]), "layr run check:ok");

    let rev_open = assert_ok(
        &run_layr(&home, Some(&a1_dir), &["review", "open", "@", "--title", "Agent 1 change"]),
        "layr review open",
    );
    let change_id = rev_open
        .split_whitespace()
        .find(|w| w.starts_with("chg-") || (w.len() >= 8 && w.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')))
        .unwrap_or("")
        .to_string();
    let rev_ls = assert_ok(&run_layr(&home, Some(&a1_dir), &["review", "ls"]), "layr review ls");
    assert!(rev_ls.contains("Agent 1 change"), "review ls: {rev_ls}");
    if !change_id.is_empty() && rev_ls.contains(&change_id) {
        assert_ok(&run_layr(&home, Some(&a1_dir), &["review", "approve", &change_id]), "layr review approve");
    }

    let a1_oid = assert_ok(&run_layr(&home, Some(&a1_dir), &["git", "rev-parse", "@"]), "rev-parse a1")
        .trim()
        .to_string();
    assert_ok(
        &run_layr(&home, Some(&main_dir), &["land", &a1_oid, "--expect", &head_after_artifact]),
        "layr land agent-1",
    );
    assert_eq!(fs::read_to_string(main_dir.join("feature.txt")).unwrap(), "from agent-1\n");

    assert_ok(&run_layr(&home, Some(&main_dir), &["close", "agent-1", "--force"]), "layr close agent-1");
    let op_log = assert_ok(&run_layr(&home, Some(&main_dir), &["undo", "--log"]), "layr undo --log");
    assert!(!op_log.trim().is_empty(), "undo --log should list operations");

    // 5. `layer`, `trust`, `daemon`, and `sys` surfaces.
    let layers_out = assert_ok(&run_layr(&home, Some(&main_dir), &["layer", "ls"]), "layr layer ls");
    assert!(layers_out.contains("main"), "layer ls: {layers_out}");
    let id_out = assert_ok(&run_layr(&home, Some(&main_dir), &["trust", "id"]), "layr trust id");
    assert!(id_out.contains("Peer ID:"), "trust id: {id_out}");
    assert_ok(
        &run_layr(&home, Some(&main_dir), &["trust", "gate", "main", "--require", "ok"]),
        "layr trust gate",
    );
    let d_stat = assert_ok(&run_layr(&home, Some(&main_dir), &["daemon", "status"]), "layr daemon status");
    assert!(d_stat.contains("layr-host:"), "daemon status: {d_stat}");
    let ver = assert_ok(&run_layr(&home, Some(&main_dir), &["sys", "version"]), "layr sys version");
    assert!(
        ver.contains(&format!("layr version {}", env!("CARGO_PKG_VERSION"))),
        "sys version: {ver}"
    );
    let node_missing = run_layr(
        &home,
        Some(&main_dir),
        &["daemon", "status", "--role", "node", "--socket", "/tmp/layr-nonexistent-node-e2e.sock"],
    );
    assert!(!node_missing.status.success(), "daemon status --role node should fail when socket is absent");
    let stats = assert_ok(&run_layr(&home, Some(&main_dir), &["sys", "stats"]), "layr sys stats");
    assert!(stats.contains("Action cache (layr-cc):"), "sys stats: {stats}");
    assert_ok(&run_layr(&home, Some(&main_dir), &["sys", "doctor"]), "layr sys doctor");

    // 6. Native MCP stdio server (`layr mcp serve`) end-to-end tool call.
    use std::io::Write as _;
    let mut mcp_child = Command::new(layr_bin())
        .current_dir(&main_dir)
        .env("LAYR_HOME", &home)
        .args(["mcp", "serve"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    {
        let mut stdin = mcp_child.stdin.take().unwrap();
        writeln!(stdin, r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{}}}}"#).unwrap();
        writeln!(stdin, r#"{{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{{}}}}"#).unwrap();
        writeln!(stdin, r#"{{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{{"name":"layr_status","arguments":{{}}}}}}"#).unwrap();
    }
    let mcp_out = mcp_child.wait_with_output().unwrap();
    assert!(mcp_out.status.success(), "layr mcp serve failed: {}", String::from_utf8_lossy(&mcp_out.stderr));
    let mcp_stdout = String::from_utf8_lossy(&mcp_out.stdout);
    assert!(mcp_stdout.contains("layr_status") && mcp_stdout.contains("layr_fork"), "mcp tools/list: {mcp_stdout}");
    assert!(mcp_stdout.contains("layer_heads"), "mcp layr_status call: {mcp_stdout}");

    let _ = fs::remove_dir_all(&home);
}
