use std::fs;
use std::path::Path;

use layr_testkit::Cost;
use serde_json::{Value, json};

use crate::support::RepoFixture;

fn snap(fx: &RepoFixture, line: &str, file: &str) {
    let dir = fx.line(line);
    fs::write(dir.join(file), format!("{line}\n")).unwrap();
    fx.layr(&dir, ["snap", "-m", &format!("{line} edits {file}")]).ok().unwrap();
}

fn latest_op(fx: &RepoFixture) -> String {
    let log = fx.layr(&fx.main, ["undo", "--log", "-n", "1", "--json"]).ok().unwrap().json_value().unwrap();
    log[0]["op_id"].as_str().unwrap().to_owned()
}

/// `layr_undo` over MCP with `cwd`: `Ok` with the undone op, or `Err` with the message.
fn mcp_undo(fx: &RepoFixture, cwd: &Path, op: Option<&str>) -> Result<Value, String> {
    let mut args = json!({ "cwd": cwd });
    if let Some(op) = op {
        args["expected_op_id"] = json!(op);
    }
    mcp_undo_from(fx, &fx.main, args)
}

/// `layr_undo` with `args` on an MCP server that runs in `server_dir`.
fn mcp_undo_from(fx: &RepoFixture, server_dir: &Path, args: Value) -> Result<Value, String> {
    let call = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": { "name": "layr_undo", "arguments": args } });
    let out = fx.layr(server_dir, ["mcp", "serve"]).stdin(format!("{call}\n")).ok().unwrap();
    let reply: Value = serde_json::from_str(out.stdout.lines().next().unwrap()).unwrap();
    let text = reply["result"]["content"][0]["text"].as_str().unwrap_or_else(|| panic!("{reply}")).to_owned();
    if reply["result"]["isError"] == true { Err(text) } else { Ok(serde_json::from_str(&text).unwrap()) }
}

/// Both `layr undo` and MCP `layr_undo` refuse from `line` with a message that names the latest op and has `why`.
fn assert_refused(fx: &RepoFixture, line: &str, why: &str) -> String {
    let op = latest_op(fx);
    let cli = fx.layr(&fx.line(line), ["undo"]).fails().unwrap().stderr;
    let mcp = mcp_undo(fx, &fx.line(line), None).unwrap_err();
    for text in [&cli, &mcp] {
        assert!(
            text.contains(why) && text.contains("layr undo --log") && text.contains(&format!("layr undo --op {op}")),
            "{why}: {text}"
        );
    }
    assert_eq!(latest_op(fx), op, "a refused undo changes nothing");
    op
}

/// Bare `layr undo` and MCP `layr_undo` undo only an op of the current line; the op of another line needs its op id. A bare undo keeps its cost contract.
#[test]
fn bare_undo_takes_only_an_op_of_the_current_line() {
    let fx = RepoFixture::init("undo-scope", "app");
    snap(&fx, "main", "base.txt");
    for line in ["a", "b"] {
        fx.layr(&fx.main, ["fork", line]).ok().unwrap();
    }
    snap(&fx, "a", "one.txt");
    snap(&fx, "a", "two.txt");

    let op = assert_refused(&fx, "b", "belongs to line 'a'");
    assert_refused(&fx, "main", "belongs to line 'a'");
    let (_, cost) = fx.layr(&fx.line("a"), ["undo", "--json"]).measure().unwrap();
    assert_eq!(cost.get(Cost::ObjectsWritten), 0);
    assert!(cost.get(Cost::DbOpens) <= 6 && cost.get(Cost::ObjectReads) <= 12, "{cost:?}");
    assert!(!fx.line("a").join("two.txt").exists());

    // With its op id, the op of line `a` can be undone from line `b`. A stale id is refused.
    let stale = fx.layr(&fx.line("b"), ["undo", "--op", &op]).fails().unwrap().stderr;
    assert!(stale.contains("a newer operation occurred"), "{stale}");
    for blank in ["", "  "] {
        assert!(mcp_undo(&fx, &fx.line("b"), Some(blank)).unwrap_err().contains("`expected_op_id` cannot be empty"));
    }
    fx.layr(&fx.line("b"), ["undo", "--op", &latest_op(&fx)]).ok().unwrap();
    assert!(!fx.line("a").join("one.txt").exists());

    // MCP undoes an op of its own line without an id.
    snap(&fx, "b", "three.txt");
    let undone = mcp_undo(&fx, &fx.line("b"), None).unwrap();
    assert_eq!(undone["kind"], "commit");
    assert!(!fx.line("b").join("three.txt").exists());
}

/// A stash that its own line pushed or popped belongs to that line. Tags, layer routing, a pop into another line and ops that change two lines are shared: they always need `--op`.
#[test]
fn stash_ops_are_owned_and_shared_ops_need_an_op_id() {
    let fx = RepoFixture::init("undo-scope-shared", "app");
    snap(&fx, "main", "base.txt");
    fx.layr(&fx.main, ["fork", "a"]).ok().unwrap();
    let a = fx.line("a");

    fs::write(a.join("wip.txt"), "wip\n").unwrap();
    fx.layr(&a, ["git", "stash", "push", "-m", "wip"]).ok().unwrap();
    assert_refused(&fx, "main", "belongs to line 'a'");
    // A pop deletes only the stash ref, which names the line.
    fx.layr(&a, ["git", "stash", "pop"]).ok().unwrap();
    assert_refused(&fx, "main", "belongs to line 'a'");
    fx.layr(&a, ["undo"]).ok().unwrap();
    assert!(fx.layr(&a, ["git", "stash", "list"]).ok().unwrap().stdout.contains("refs/stash/a/"));

    // Line `b` pops the stash of `a`: the files of one line and the ref of another.
    fx.layr(&fx.main, ["fork", "b"]).ok().unwrap();
    let list = fx.layr(&a, ["git", "stash", "list"]).ok().unwrap().stdout;
    let stash = list.split_whitespace().find(|w| w.starts_with("refs/stash/a/")).unwrap();
    fx.layr(&fx.line("b"), ["git", "stash", "pop", stash]).ok().unwrap();
    for line in ["a", "b"] {
        assert_refused(&fx, line, "changed several lines or shared state");
    }
    fx.layr(&a, ["undo", "--op", &latest_op(&fx)]).ok().unwrap();
    assert!(fx.layr(&a, ["git", "stash", "list"]).ok().unwrap().stdout.contains(stash));

    fx.layr(&a, ["git", "tag", "v1"]).ok().unwrap();
    let op = assert_refused(&fx, "a", "changed several lines or shared state");
    fx.layr(&a, ["undo", "--op", &op]).ok().unwrap();
    assert!(!fx.layr(&a, ["git", "tag"]).ok().unwrap().stdout.contains("v1"));
}

/// Undo never removes a created line that has edits, with or without `--op`: it points to `layr close`.
#[test]
fn undo_refuses_to_drop_a_forked_line_with_edits() {
    let fx = RepoFixture::init("undo-scope-fork", "app");
    snap(&fx, "main", "base.txt");
    fx.layr(&fx.main, ["fork", "a"]).ok().unwrap();
    let (a, op) = (fx.line("a"), latest_op(&fx));
    fs::write(a.join("draft.txt"), "draft\n").unwrap();
    for args in [&["undo"][..], &["undo", "--op", &op]] {
        for dir in [&fx.main, &a] {
            let err = fx.layr(dir, args.iter().copied()).fails().unwrap().stderr;
            assert!(err.contains("created line 'a'") && err.contains("layr close a"), "{args:?}: {err}");
        }
    }
    assert!(mcp_undo(&fx, &fx.main, Some(&op)).unwrap_err().contains("layr close a"));
    assert_eq!(fs::read_to_string(a.join("draft.txt")).unwrap(), "draft\n");
}

/// `undo --op` takes back a clean fork: its folder goes to the trash, its branch goes, and a bare undo then reaches the op before it. A bare undo of the fork is refused.
#[test]
fn undo_with_an_op_id_takes_back_a_clean_fork() {
    let fx = RepoFixture::init("undo-clean-fork", "app");
    snap(&fx, "main", "base.txt");
    snap(&fx, "main", "next.txt");
    fx.layr(&fx.main, ["fork", "a"]).ok().unwrap();
    let (a, op) = (fx.line("a"), latest_op(&fx));
    let bare = fx.layr(&fx.main, ["undo"]).fails().unwrap().stderr;
    assert!(bare.contains("layr close a") && bare.contains(&format!("layr undo --op {op}")) && a.is_dir(), "{bare}");
    fx.layr(&fx.main, ["undo", "--op", &op]).ok().unwrap();
    assert!(!a.exists());
    assert!(!fx.layr(&fx.main, ["git", "ref", "list"]).ok().unwrap().stdout.contains("refs/heads/a"));

    // The name is free again. A folder that is already gone needs no check, a kept attached folder stays.
    fx.layr(&fx.main, ["fork", "a"]).ok().unwrap();
    fs::remove_dir_all(&a).unwrap();
    assert_eq!(mcp_undo(&fx, &fx.main, Some(&latest_op(&fx))).unwrap()["kind"], "line_new");
    let holder = fx.sb.dir().join("holder");
    let attached = holder.join("att");
    fx.layr(&fx.main, ["fork", "att", "--attach", attached.to_str().unwrap()]).ok().unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // A folder that cannot be read may hold edits.
        let mode = |bits| fs::set_permissions(&holder, fs::Permissions::from_mode(bits)).unwrap();
        mode(0o000);
        let err = fx.layr(&fx.main, ["undo", "--op", &latest_op(&fx)]).fails().unwrap().stderr;
        mode(0o755);
        assert!(err.contains("cannot read") && err.contains("layr close att"), "{err}");
    }
    fx.layr(&fx.main, ["undo", "--op", &latest_op(&fx)]).ok().unwrap();
    assert!(attached.join("base.txt").is_file());

    let list = fx.layr(&fx.main, ["ls"]).ok().unwrap().stdout;
    assert_eq!(list.lines().count(), 1, "only main is left: {list}");
    fx.layr(&fx.main, ["undo"]).ok().unwrap();
    assert!(!fx.main.join("next.txt").exists() && fx.main.join("base.txt").exists());
}

/// Outside every line a bare undo has no line to check the op against: CLI and MCP refuse it. `-l` or `--op` settles it, and `-l` must name a line that exists.
#[test]
fn undo_outside_a_line_needs_a_line_or_an_op_id() {
    let fx = RepoFixture::init("undo-outside", "app");
    for file in ["one.txt", "two.txt", "three.txt"] {
        snap(&fx, "main", file);
    }
    let project_dir = fx.main.join("../..").canonicalize().unwrap();
    let op = latest_op(&fx);
    let cli = fx.layr(&project_dir, ["undo"]).fails().unwrap().stderr;
    let mcp = mcp_undo_from(&fx, &project_dir, json!({})).unwrap_err();
    for text in [&cli, &mcp] {
        assert!(text.contains("not inside a line") && text.contains("-l <line>") && text.contains("--op <id>"), "{text}");
    }
    for args in [&["undo"][..], &["undo", "--op", &op]] {
        let err = fx.layr(&project_dir, [&["-l", "nosuch"], args].concat()).fails().unwrap().stderr;
        assert!(err.contains("line 'nosuch' not found"), "{args:?}: {err}");
    }
    assert_eq!(latest_op(&fx), op);
    fx.layr(&project_dir, ["undo", "--op", &op]).ok().unwrap();
    fx.layr(&project_dir, ["-l", "main", "undo"]).ok().unwrap();
    assert!(fx.main.join("one.txt").exists() && !fx.main.join("two.txt").exists());
}

/// A line that came back from the archive after an op was not created by it. Undo reports that the lines changed since, and keeps the line.
#[test]
fn undo_does_not_blame_an_op_for_a_restored_line() {
    let fx = RepoFixture::init("undo-restored", "app");
    snap(&fx, "main", "base.txt");
    fx.layr(&fx.main, ["fork", "a"]).ok().unwrap();
    fx.layr(&fx.main, ["sys", "archive", "a"]).ok().unwrap();
    snap(&fx, "main", "next.txt");
    fx.layr(&fx.main, ["sys", "restore", "a"]).ok().unwrap();
    let op = latest_op(&fx);
    for args in [&["undo"][..], &["undo", "--op", &op]] {
        let err = fx.layr(&fx.main, args.iter().copied()).fails().unwrap().stderr;
        assert!(err.contains("lines diverged since op") && !err.contains("created line"), "{args:?}: {err}");
    }
    assert!(fx.line("a").join("base.txt").is_file() && fx.main.join("next.txt").is_file());
}

/// An undo rewrites only the row of the line whose head it moves. The epoch, storage id and other state of a sibling can be newer than the op and stay.
#[test]
fn undo_keeps_the_rows_of_other_lines() {
    let fx = RepoFixture::init("undo-rows", "app");
    snap(&fx, "main", "base.txt");
    for line in ["a", "b"] {
        fx.layr(&fx.main, ["fork", line]).ok().unwrap();
    }
    snap(&fx, "a", "one.txt");
    let db = rusqlite::Connection::open(fx.sb.home().join("projects/app/meta.sqlite")).unwrap();
    db.execute("UPDATE lines SET active_epoch = 7, storage_id = '-moved', dirty_paths_json = '[\"x\"]', write_activity_gen = 41 WHERE name = 'b'", []).unwrap();
    let row = |name: &str| -> Vec<rusqlite::types::Value> {
        db.query_row("SELECT * FROM lines WHERE name = ?1", [name], |r| {
            (0..r.as_ref().column_count()).map(|i| r.get(i)).collect()
        })
        .unwrap()
    };
    let before = (row("a"), row("b"), row("main"));
    fx.layr(&fx.line("a"), ["undo"]).ok().unwrap();
    assert!(!fx.line("a").join("one.txt").exists() && row("a") != before.0);
    assert_eq!((row("b"), row("main")), (before.1, before.2));
}

/// An op log from a version that did not store `is_attached`: undo of a close restores a line outside its managed folder as attached, and a managed line as managed.
#[test]
fn undo_reads_op_logs_without_the_attached_flag() {
    let fx = RepoFixture::init("undo-old-log", "app");
    snap(&fx, "main", "base.txt");
    let attached = fx.sb.dir().join("att");
    fx.layr(&fx.main, ["fork", "att", "--attach", attached.to_str().unwrap()]).ok().unwrap();
    fx.layr(&fx.main, ["fork", "b"]).ok().unwrap();
    for line in ["b", "att"] {
        fx.layr(&fx.main, ["close", line]).ok().unwrap();
    }
    let db = rusqlite::Connection::open(fx.sb.home().join("projects/app/meta.sqlite")).unwrap();
    for flag in ["true", "false"] {
        let field = format!(",\"is_attached\":{flag}");
        let edited = db
            .execute(
                "UPDATE op_log SET before_json = replace(before_json, ?1, ''), after_json = replace(after_json, ?1, '')",
                [&field],
            )
            .unwrap();
        assert!(edited > 0);
    }
    let left: i64 = db
        .query_row("SELECT count(*) FROM op_log WHERE before_json || after_json LIKE '%is_attached%'", [], |r| r.get(0))
        .unwrap();
    assert_eq!(left, 0);
    for (line, flag) in [("att", true), ("b", false)] {
        fx.layr(&fx.main, ["undo", "--op", &latest_op(&fx)]).ok().unwrap();
        let stored: bool = db.query_row("SELECT is_attached FROM lines WHERE name = ?1", [line], |r| r.get(0)).unwrap();
        assert_eq!(stored, flag, "{line}");
    }
}
