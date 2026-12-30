//! CLI and MCP must check the same immutable candidate without moving a ref.
// # ci: macos overlayfs
use serde_json::{Value, json};
use std::fs;
use std::io::Write;
use std::process::{Command, Stdio};

#[test]
fn preview_checks_combined_changes_and_never_approves_them() {
    let home = std::env::temp_dir().join(format!("preview-{}", uuid::Uuid::now_v7()));
    let repo = layr_core::Repo::init(&home, "demo").unwrap();
    let line = |name: &str| home.join("projects/demo/lines").join(name);
    let command = |name: &str| {
        let mut cmd = Command::new(crate::support::layr_bin());
        cmd.current_dir(line(name)).arg("--home").arg(&home);
        cmd
    };
    let run = |name: &str, args: &[&str], ok: bool| {
        let out = command(name).args(args).output().unwrap();
        assert_eq!(out.status.success(), ok, "{args:?} {out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    let preview =
        |name: &str, pass: bool| -> Value { serde_json::from_str(&run(name, &["land", "--preview", "--json"], pass)).unwrap() };
    let head = |name| repo.get_line(name).unwrap().unwrap().layer_heads["main"].clone();
    let state = || {
        let counts: (i64, i64, i64) = repo
            .db
            .read(|conn| {
                Ok(conn.query_row(
                    "SELECT (SELECT count(*) FROM attachments), (SELECT count(*) FROM cache_entries),
                        (SELECT count(*) FROM op_log)",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )?)
            })
            .unwrap();
        let refs = repo.list_refs(None, None).unwrap();
        let heads = repo.list_lines().unwrap().into_iter().map(|l| (l.name, l.layer_heads)).collect::<Vec<_>>();
        json!([counts, refs, heads])
    };

    let main = line("main");
    for name in ["workers", "memory"] {
        fs::write(main.join(name), "2\n").unwrap();
    }
    fs::write(
        main.join("layr.toml"),
        r#"
[checks.budget]
command = "w=$(cat workers) && m=$(cat memory) && echo $((w*m)) && echo warm > build/output && test $((w*m)) -le 8"
inputs = ["workers", "memory"]
[checks.verify]
save_caches = true
command = "grep -qx warm build/output"
[caches.build]
path = "build"
"#,
    )
    .unwrap();
    run("main", &["snap", "-m", "base"], true);
    for name in ["workers", "memory", "conflict"] {
        run("main", &["fork", name], true);
        let (file, value) = if name == "conflict" { ("workers", "3\n") } else { (name, "4\n") };
        fs::write(line(name).join(file), value).unwrap();
        run(name, &["snap", "-m", "increase"], true);
    }
    assert_eq!(preview("workers", true)["status"], "unchecked");
    repo.protect_ref("refs/heads/main", vec!["budget".into(), "verify".into()], false).unwrap();
    let before = state();
    let first = preview("workers", true);
    let second = preview("memory", true);
    for p in [&first, &second] {
        assert_eq!(p["status"], "passed", "{p}");
        assert_eq!(p["candidate_oid"], p["source_oid"]);
        assert_eq!(p["checks"]["budget"]["exit_code"], 0);
        assert_eq!(p["checks"]["verify"]["exit_code"], 0);
    }
    assert_eq!(state(), before);
    let apply = |p: &Value, ok| {
        let args = p["apply"].as_array().unwrap().iter().map(|a| a.as_str().unwrap()).collect::<Vec<_>>();
        run("main", &args, ok)
    };
    apply(&first, true);
    assert_eq!(head("main"), first["source_oid"]);
    apply(&second, false);
    let before = state();
    let conflict = preview("conflict", false);
    assert_eq!(conflict["status"], "conflict");
    assert_eq!(conflict["conflicts"], json!(["workers"]));
    assert_eq!(conflict["checks"], json!({}));
    assert_eq!(state(), before);

    // The incoming revision attempts to replace the budget check with a no-op.
    let src = line("memory");
    fs::write(src.join("layr.toml"), "[checks.budget]\ncommand = 'true'\n").unwrap();
    for flags in [&[][..], &["--queue"], &["--drain"], &["--close"], &["--rebase"], &["-m", "no"]] {
        let args = [&["land", "--preview"][..], flags].concat();
        run("memory", &args, false);
        assert_eq!(state(), before);
    }
    run("memory", &["snap", "-m", "replace check"], true);
    let before = state();
    let failed = preview("memory", false);
    assert_eq!(failed["status"], "failed", "{failed}");
    assert_eq!(failed["source_oid"], head("memory"));
    assert_eq!(failed["target_oid"], head("main"));
    assert!(failed["apply"].is_null());
    let check = &failed["checks"]["budget"];
    assert_eq!(check["exit_code"], 1);
    let log = layr_objects::ObjectId::from_hex(check["log_ref"].as_str().unwrap()).unwrap();
    assert_eq!(repo.pool.get_blob(&log).unwrap(), b"16\n");
    let mut child = command("memory").args(["mcp", "serve"]).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
    let req = json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"layr_land","arguments":{"preview":true}}});
    writeln!(child.stdin.take().unwrap(), "{req}").unwrap();
    let reply: Value = serde_json::from_slice(&child.wait_with_output().unwrap().stdout).unwrap();
    let mcp: Value = serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(mcp["tree"], failed["tree"]);
    assert_eq!(mcp["status"], "failed");
    assert_ne!(mcp["checks"]["budget"]["run_id"], check["run_id"]);
    assert_eq!(state(), before);
    assert_eq!(fs::read_to_string(main.join("memory")).unwrap(), "2\n");
    assert_eq!(fs::read_to_string(src.join("workers")).unwrap(), "2\n");
    fs::remove_dir_all(&home).unwrap();
}
