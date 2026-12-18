//! Comparisons use the same local work runner, even when the baseline is red.
// # ci: macos overlayfs
use serde_json::{Value, json};
use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};

struct Fixture {
    home: PathBuf,
    root: PathBuf,
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.home);
    }
}
impl Fixture {
    fn new() -> Self {
        let home = std::env::temp_dir().join(format!("compare-{}", uuid::Uuid::now_v7()));
        layr_core::Repo::init(&home, "demo").unwrap();
        Self { root: home.join("projects/demo/lines/main"), home }
    }
    fn write(&self, path: &str, data: &str) {
        fs::write(self.root.join(path), data).unwrap();
    }
    fn cli(&self) -> Command {
        let mut c = Command::new(crate::support::layr_bin());
        c.env_remove("CARGO_TARGET_DIR").current_dir(&self.root).arg("--home").arg(&self.home).arg("--json");
        c
    }
    fn snap(&self) {
        assert!(self.cli().args(["snap", "-m", "fixture"]).status().unwrap().success());
    }
    fn mcp(&self, req: Value) -> Value {
        let mut child = self.cli().args(["mcp", "serve"]).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
        writeln!(child.stdin.take().unwrap(), "{req}").unwrap();
        let reply: Value = serde_json::from_slice(&child.wait_with_output().unwrap().stdout).unwrap();
        serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
    }
    fn run(&self, args: &[&str]) -> Value {
        let out = self.cli().arg("run").args(args).output().unwrap();
        let reply: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|_| panic!("{out:?}"));
        assert_eq!(out.status.code().unwrap(), reply["exit_code"]);
        reply
    }
}

#[test]
fn isolate_only_the_requested_failure_and_preserve_inputs() {
    let t = Fixture::new();
    t.write("gone", "base");
    t.write("layr.toml", "[checks.pair]\ncommand = \"if test -f added && test ! -f gone; then echo target; exit 7; fi\"\n");
    t.snap();
    fs::remove_file(t.root.join("gone")).unwrap();
    t.write("added", "new");
    for i in 0..6 {
        t.write(&format!("noise{i}"), "other");
    }
    let args = ["--minimize", "target", "--check", "pair"];
    let result = t.run(&args);
    assert_eq!(result["changed_files"], 8);
    assert_eq!(result["minimization"]["paths"], json!(["added", "gone"]));
    assert_eq!(result["minimization"]["status"], "one_minimal");
    assert_eq!(result["current"]["exit_code"], 7);
    let id = result["current"]["id"].as_str().unwrap();
    assert_eq!(t.run(&["--id", id, "--wait", "--cursor", "0"])["log"], "target\n");
    assert!(t.cli().args(["fork", "copy", "--from", &format!("run:{id}")]).status().unwrap().success());
    assert_eq!(fs::read_to_string(t.root.with_file_name("copy").join("added")).unwrap(), "new");
    assert!(!t.root.join("gone").exists());
    let partial = t.run(&[
        "--minimize",
        "target",
        "--",
        "sh",
        "-c",
        "if test -f added; then if test -f gone; then echo decoy; else echo target; fi; exit 7; fi",
    ]);
    assert_eq!(partial["minimization"]["status"], "unresolved");
    for (command, want_base_exit, want_base_matches, want_work_exit, want_work_matches) in [
        ("exit 0", 0, 0, 0, 0),
        ("echo target; exit 7", 7, 1, 7, 1),
        ("if test -f added; then echo other; exit 7; fi", 0, 0, 7, 0),
    ] {
        let min = &t.run(&["--minimize", "target", "--", "sh", "-c", command])["minimization"];
        assert_eq!(min["status"], "invalid_endpoints", "{min}");
        assert_eq!(min["base_exit"], want_base_exit, "{min}");
        assert_eq!(min["base_matches"], want_base_matches, "{min}");
        assert_eq!(min["work_exit"], want_work_exit, "{min}");
        assert_eq!(min["work_matches"], want_work_matches, "{min}");
    }
    // Duplicate matching lines and substring matches both minimize cleanly (`>= 1` contract).
    for command in [
        "if test -f added; then echo target; echo target; exit 7; fi",
        "if test -f added; then echo 'FAIL: target panic'; echo 'summary: target'; exit 7; fi",
    ] {
        let min = &t.run(&["--minimize", "target", "--", "sh", "-c", command])["minimization"];
        assert_eq!(min["status"], "one_minimal", "{min}");
        assert_eq!(min["paths"], json!(["added"]), "{min}");
    }
    for flag in ["--bg", "--keep", "--save-caches", "--no-cache"] {
        assert!(!t.cli().args(["run", "--minimize", "target", flag, "--check", "pair"]).output().unwrap().status.success());
    }
    let marker = t.home.join("first");
    let unstable = t.run(&[
        "--minimize",
        "target",
        "--",
        "sh",
        "-c",
        "if test -f added && test ! -f \"$1\"; then touch \"$1\"; echo target; exit 7; fi",
        "sh",
        marker.to_str().unwrap(),
    ]);
    assert_eq!(unstable["minimization"]["status"], "unstable");
}

#[test]
fn compare_duplicate_diagnostics_with_line_shifts_and_read_mcp_logs() {
    let t = Fixture::new();
    let source = |names: &[&str]| names.iter().map(|name| format!("fn {name}() {{\n    missing();\n}}\n")).collect::<String>();
    t.write("lib.rs", &source(&["one", "two"]));
    t.snap();
    t.write("lib.rs", &format!("\n\n{}", source(&["two", "three"])));
    let cmd = ["rustc", "--crate-type=lib", "--emit=metadata", "--error-format=json", "./lib.rs"];
    let req = json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"layr_run","arguments":{
        "cwd":t.root,"compare":"HEAD","no_private":true,"command":cmd}}});
    let v = t.mcp(req);
    let d = &v["diagnostics"];
    assert_eq!(d["unclassified"], json!({"base":0,"current":0}), "{v}");
    assert!(d["warning"].is_null());
    assert_eq!(d["new_count"], 1, "{v}");
    assert_eq!(d["existing_count"], 1);
    assert_eq!(d["existing"][0]["base_line"], 5);
    assert_eq!(d["existing"][0]["line"], 4);
    assert_eq!(d["not_seen_count"], 1);
    assert_eq!(v["exit_code"], 1);
    let unparsed = t.run(&["--compare", "HEAD", "--", "sh", "-c", "echo unexpected; exit 9"]);
    assert!(unparsed["diagnostics"]["warning"].is_string());
    assert_eq!(unparsed["exit_code"], 9);
    assert!(!t.root.join("liblib.rmeta").exists());
}

#[test]
fn file_to_directory_is_inconclusive_and_preserves_reports() {
    let t = Fixture::new();
    t.write("node", "file");
    t.write("layr.toml", "[checks.fail]\ncommand = \"if test -f node/data; then echo broken; exit 1; fi\"\n");
    t.snap();
    fs::remove_file(t.root.join("node")).unwrap();
    fs::create_dir(t.root.join("node")).unwrap();
    t.write("node/data", "new");
    let v = t.run(&["check:fail", "--minimize", "broken"]);
    assert_eq!(v["minimization"]["status"], "unresolved");
    assert!(v["base"]["id"].is_string() && v["current"]["id"].is_string());
}

#[test]
fn nested_workspace_comparison_uses_repository_paths() {
    let t = Fixture::new();
    fs::create_dir_all(t.root.join("inner/src")).unwrap();
    t.write("inner/Cargo.toml", "[package]\nname='sample'\nversion='1.0.0'\nedition='2024'\n");
    t.write("inner/src/lib.rs", "pub fn read()->u32 {missing()}");
    t.snap();
    t.write("inner/src/lib.rs", "\n\npub fn read()->u32 {missing()}");
    let v = t.run(&["--compare", "HEAD", "--", "cargo", "check", "--offline", "--manifest-path", "inner/Cargo.toml"]);
    assert_eq!(v["diagnostics"]["existing"][0]["path"], "inner/src/lib.rs", "{v}");
    t.write("layr.toml", "[checks.unit]\ncommand='true'");
    assert!(!t.cli().args(["run", "--compare", "HEAD", "--", "true"]).status().unwrap().success());
}

#[test]
fn a_large_irreducible_change_stops_at_the_budget() {
    let t = Fixture::new();
    t.write("base", "initial");
    t.snap();
    for i in 0..40 {
        t.write(&format!("part{i}"), "new");
    }
    let v = t.run(&["--minimize", "bad", "--", "sh", "-c", "set -- part*; if [ $# -eq 40 ]; then echo bad; exit 1; fi"]);
    assert_eq!(v["runs"], 64);
    assert_eq!(v["minimization"]["status"], "budget_exhausted");
    assert!(v["minimization"]["paths"].is_null());
}

#[test]
fn a_common_basename_requires_unique_source_evidence() {
    let t = Fixture::new();
    fs::create_dir(t.root.join("nested")).unwrap();
    t.write("nested/lib.rs", "fn unrelated(){}");
    t.write("lib.rs", "fn main(){missing();}");
    t.snap();
    t.write("lib.rs", "\nfn main(){missing();}");
    let cmd = ["--compare", "HEAD", "--", "rustc", "--emit=metadata", "--error-format=json", "lib.rs"];
    assert_eq!(t.run(&cmd)["diagnostics"]["existing_count"], 1);
    t.write("nested/lib.rs", "\nfn main(){missing();}");
    let v = t.run(&cmd);
    assert_eq!(v["diagnostics"]["existing_count"], 0);
    assert!(v["diagnostics"]["warning"].is_string());
}

#[test]
fn moving_an_error_between_same_named_methods_is_not_a_match() {
    let t = Fixture::new();
    let method = |name: &str, body: &str| {
        format!(
            "struct {name};\nimpl Default for {name} {{\n    fn default() -> Self {{\n        // fn default\n        {body}\n        {name}\n    }}\n}}\n"
        )
    };
    t.write("lib.rs", &(method("A", "missing();") + &method("B", "")));
    t.snap();
    t.write("lib.rs", &(method("A", "") + &method("B", "missing();")));
    let v = t.run(&["--compare", "HEAD", "--", "rustc", "--crate-type=lib", "--emit=metadata", "lib.rs"]);
    let d = &v["diagnostics"];
    assert_eq!(d["unclassified"], json!({"base":0,"current":0}), "{v}");
    assert!(d["warning"].is_null());
    assert_eq!(d["new_count"], 1, "{v}");
    assert_eq!(d["existing_count"], 0);
    assert_eq!(d["not_seen_count"], 1);
}

#[test]
fn identical_generic_methods_do_not_hide_a_new_error() {
    let t = Fixture::new();
    let method = |name: &str, body: &str| {
        format!("struct {name}<T>(T);\nimpl<T> {name}<T> {{\n    fn run(&self) {{\n        {body}\n    }}\n}}\n")
    };
    t.write("lib.rs", &(method("A", "missing();") + &method("B", "")));
    t.snap();
    t.write("lib.rs", &(method("A", "") + &method("B", "missing();")));
    let v = t.run(&["--compare", "HEAD", "--", "rustc", "--crate-type=lib", "--emit=metadata", "lib.rs"]);
    let d = &v["diagnostics"];
    assert_eq!(d["unclassified"], json!({"base":0,"current":0}), "{v}");
    assert!(d["warning"].is_null());
    assert_eq!(d["new_count"], 1, "{v}");
    assert_eq!(d["existing_count"], 0);
    assert_eq!(d["not_seen_count"], 1);
}

#[test]
fn moving_an_error_in_a_field_or_multiline_header_is_visible() {
    let t = Fixture::new();
    let code = |a: &str, b: &str| {
        format!(
            "struct A<T> {{
    x: {a},
    y:T,
}}
struct B<T> {{
    x: {b},
    y:T,
}}
impl<T> A<T>
where
    T: {a}Bound,
{{}}
impl<T> B<T>
where
    T: {b}Bound,
{{}}
type Valid=u32;
trait ValidBound {{}}"
        )
    };
    t.write("lib.rs", &code("Missing", "Valid"));
    t.snap();
    t.write("lib.rs", &code("Valid", "Missing"));
    let v = t.run(&["--compare", "HEAD", "--", "rustc", "--crate-type=lib", "--emit=metadata", "lib.rs"]);
    let d = &v["diagnostics"];
    assert_eq!(d["new_count"], 2, "{v}");
    assert_eq!(d["existing_count"], 0);
    assert_eq!(d["not_seen_count"], 2);
    assert!(d["warning"].is_null());
}

#[test]
fn narrow_distant_hunks_and_adjacent_edits_and_report_exact_original_lines() {
    let t = Fixture::new();
    let gap = (0..12).map(|i| format!("gap-{i}\n")).collect::<String>();
    let original = format!("header\n{gap}comment\nleft=0\nright=0\n{gap}tail\n");
    t.write("input", &original);
    t.snap();
    let changed = format!("extra\nheader\n{gap}updated\nleft=1\nright=1\n{gap}end\n");
    t.write("input", &changed);
    t.write("noise", "noise");
    let reply = t.run(&[
        "--minimize",
        "target",
        "--",
        "sh",
        "-c",
        "if grep -qx left=1 input && grep -qx right=1 input; then echo target; exit 7; fi",
    ]);
    let m = &reply["minimization"];
    assert_eq!(m["granularity"], "line", "{reply}");
    assert_eq!(m["paths"], json!(["input"]));
    assert!(m["stopped"].is_null());
    let loc = &m["locations"][0];
    assert_eq!(loc["base"]["start_line"], 15);
    assert_eq!(loc["base"]["end_line"], 16);
    assert_eq!(loc["work"], json!({"source":"worktree","start_line":16,"end_line":17}));
    let patch = m["diff"].as_str().unwrap();
    assert!(patch.contains("-left=0\n-right=0\n+left=1\n+right=1\n"));
    assert!(!patch.contains("updated") && !patch.contains("extra") && !patch.contains("end"));
    assert_eq!(fs::read_to_string(t.root.join("input")).unwrap(), changed);
    assert_eq!(reply["current"]["freshness"], "current");
    let rev = loc["base"]["rev"].as_str().unwrap();
    let why = t.cli().args(["why", "--rev", rev, "-L", "15,16", "input"]).output().unwrap();
    let origin = &serde_json::from_slice::<Value>(&why.stdout).unwrap()["origins"][0];
    for key in ["oid", "author", "timestamp"] {
        assert!(!origin[key].is_null());
        assert_eq!(loc["base"]["origins"][0][key], origin[key]);
    }
    let base = t.home.join("apply");
    fs::create_dir(&base).unwrap();
    fs::write(base.join("input"), &original).unwrap();
    let mut apply = Command::new("git").current_dir(&base).args(["apply", "-"]).stdin(Stdio::piped()).spawn().unwrap();
    apply.stdin.take().unwrap().write_all(patch.as_bytes()).unwrap();
    assert!(apply.wait().unwrap().success());
    assert_eq!(fs::read_to_string(base.join("input")).unwrap(), original.replace("=0", "=1"));
}

#[test]
fn saved_and_unsaved_lines_use_separate_history_even_with_the_same_path() {
    let t = Fixture::new();
    let save = |name: &str| {
        let o = t
            .cli()
            .env("LAYR_AUTHOR_NAME", name)
            .env("LAYR_AUTHOR_EMAIL", "test@example.org")
            .args(["snap", "-m", name])
            .output()
            .unwrap();
        serde_json::from_slice::<Value>(&o.stdout).unwrap()[0].clone()
    };
    t.write("a", "old\n");
    let a = save("Earlier");
    t.write("a", "bad\n");
    let b = save("Later");
    t.write("other", "dirty");
    let args = [
        "--compare",
        a["oid"].as_str().unwrap(),
        "--minimize",
        "hit",
        "--",
        "sh",
        "-c",
        "if grep -q bad a; then echo hit; exit 1;fi",
    ];
    let v = t.run(&args);
    let loc = &v["minimization"]["locations"][0];
    for (side, commit) in [("base", &a), ("work", &b)] {
        assert_eq!(loc[side]["rev"], commit["oid"], "{v}");
        for key in ["oid", "author", "timestamp"] {
            assert_eq!(loc[side]["origins"][0][key], commit[key]);
        }
    }
    t.write("a", "bad again\n");
    let mixed = t.run(&args);
    let loc = &mixed["minimization"]["locations"][0];
    assert_eq!(loc["work"], json!({"start_line":1,"end_line":1,"source":"worktree"}));
    assert_eq!(loc["base"]["origins"][0]["oid"], a["oid"]);
}

#[test]
fn insert_delete_crlf_eof_and_unrelated_build_failure() {
    let t = Fixture::new();
    t.write("a", "α\r\nΩ");
    t.write("b", "top\nremove\ntail\n");
    t.snap();
    t.write("a", "ignore\r\nα\r\ntrigger\r\nΩ");
    t.write("b", "top\ntail\nnoise\n");
    let v = t.run(&[
        "--minimize",
        "hit",
        "--",
        "sh",
        "-c",
        r#"if test "$(cat a | tr -d '\r' | tail -n 2 | head -n 1)" = trigger && ! grep -q remove b; then echo hit; exit 7; fi"#,
    ]);
    let m = &v["minimization"];
    assert_eq!(m["granularity"], "line", "{v}");
    assert_eq!(m["paths"], json!(["a", "b"]));
    assert_eq!(m["locations"][0]["work"]["start_line"], 3);
    assert!(m["locations"][0]["base"].is_null());
    assert_eq!(m["locations"][1]["base"]["start_line"], 2);
    assert!(m["locations"][1]["work"].is_null());
    assert!(m["diff"].as_str().unwrap().contains("+trigger\r\n"));
    assert!(m["diff"].as_str().unwrap().contains("\\ No newline at end of file"));
    t.write("a", "dependency\nuse\n");
    let v = t.run(&[
        "--minimize",
        "hit",
        "--",
        "sh",
        "-c",
        "if grep -qx use a; then grep -qx dependency a || exit 9; echo hit; exit 7; fi",
    ]);
    let m = &v["minimization"];
    assert_eq!(m["status"], "one_minimal", "{v}");
    assert_eq!(m["granularity"], "hunk");
    assert_eq!(m["stopped"], "unresolved");
    assert!(m["unrelated"].as_u64().unwrap() > 0);
}

#[test]
fn one_budget_and_replayed_proof_even_when_line_refinement_fails() {
    let t = Fixture::new();
    t.write("a", &"old\n".repeat(40));
    t.snap();
    t.write("a", &"new\n".repeat(40));
    let v = t.run(&["--minimize", "hit", "--", "sh", "-c", "if test $(grep -c new a) -eq 40; then echo hit;exit 1;fi"]);
    assert_eq!(v["runs"], 64, "{v}");
    assert_eq!(v["minimization"]["granularity"], "hunk");
    assert_eq!(v["minimization"]["stopped"], "budget_exhausted");
    let marker = t.home.join("first");
    let v=t.run(&["--minimize","hit","--","sh","-c",r#"if grep -q new a; then if test $(grep -c new a) -eq 1; then test ! -f "$1" || exit 0; touch "$1"; fi; echo hit;exit 1;fi"#,"sh",marker.to_str().unwrap()]);
    assert_eq!(v["minimization"]["status"], "unstable", "{v}");
    assert_eq!(v["exit_code"], 2);
}

#[test]
fn binary_and_mode_changes_stay_whole() {
    let t = Fixture::new();
    use std::os::unix::fs::PermissionsExt;
    t.write("asset", "base\0");
    t.write("script", "before\n");
    t.snap();
    t.write("asset", "new\0");
    t.write("script", "after\n");
    fs::set_permissions(t.root.join("script"), fs::Permissions::from_mode(0o755)).unwrap();
    let v = t.run(&["--minimize", "hit", "--", "sh", "-c", "if test -x script && grep -q new asset; then echo hit; exit 1;fi"]);
    let m = &v["minimization"];
    assert_eq!(m["whole_files"], json!(["asset", "script"]), "{v}");
    assert_eq!(m["granularity"], "file");
    assert!(m["diff"].is_null());
}

#[test]
fn patch_does_not_redirect_a_date_like_filename_to_a_sibling() {
    let t = Fixture::new();
    let path = "a 2020-04-04 10:20:30";
    t.write("a", "old\n");
    t.write(path, "old\n");
    t.snap();
    t.write(path, "new\n");
    let reply = t.run(&["--minimize", "hit", "--", "sh", "-c", "if grep -qx new \"$1\"; then echo hit;exit 1;fi", "sh", path]);
    let patch = reply["minimization"]["diff"].as_str().unwrap();
    t.write(path, "old\n");
    let mut apply = Command::new("git").current_dir(&t.root).args(["apply", "-"]).stdin(Stdio::piped()).spawn().unwrap();
    apply.stdin.take().unwrap().write_all(patch.as_bytes()).unwrap();
    assert!(apply.wait().unwrap().success());
    assert_eq!(fs::read_to_string(t.root.join("a")).unwrap(), "old\n");
    assert_eq!(fs::read_to_string(t.root.join(path)).unwrap(), "new\n");
}

#[test]
fn subsets_cannot_concatenate_two_unterminated_lines() {
    let t = Fixture::new();
    t.write("a", "first");
    t.snap();
    t.write("a", "first\nnoise\nsecond");
    let v = t.run(&["--minimize", "hit", "--", "sh", "-c", "if grep -q second a; then echo hit;exit 1;fi"]);
    let m = &v["minimization"];
    assert_eq!(m["granularity"], "line", "{v}");
    assert_eq!(m["unrelated"], 0);
    assert_eq!(m["locations"][0]["work"]["start_line"], 3);
    let diff = m["diff"].as_str().unwrap();
    assert!(diff.contains("+first\n+second"));
    assert!(!diff.contains("noise"));
    t.write("a", "changed\nsecond");
    let v = t.run(&["--minimize", "hit", "--", "sh", "-c", "if grep -q second a; then echo hit;exit 1;fi"]);
    let m = &v["minimization"];
    assert_eq!(m["granularity"], "hunk", "{v}");
    assert_eq!(m["stopped"], "unresolved");
    assert_eq!(m["unrelated"], 0);
    assert!(!m["diff"].as_str().unwrap().contains("firstsecond"));
}

#[test]
fn repeated_identical_edits_cannot_consume_unbounded_subset_attempts() {
    let t = Fixture::new();
    t.write("a", "");
    t.snap();
    t.write("a", &"same\n".repeat(1024));
    let v = t.run(&["--minimize", "hit", "--", "sh", "-c", "if test $(wc -l < a) -eq 1024; then echo hit;exit 1;fi"]);
    let m = &v["minimization"];
    assert_eq!(m["granularity"], "hunk", "{v}");
    assert_eq!(m["stopped"], "budget_exhausted");
    assert!(v["runs"].as_u64().unwrap() < 64);
}

#[test]
fn mcp_exposes_line_evidence_and_resolves_its_why_range() {
    let t = Fixture::new();
    t.write("demo", "old\nnext\n");
    t.snap();
    t.write("demo", "new\nnoise\n");
    let call = |name: &str, arguments: Value| {
        t.mcp(json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":name,"arguments":arguments}}))
    };
    let r = call(
        "layr_run",
        json!({"cwd":t.root,"minimize":"hit","command":["sh","-c","if grep -q new demo; then echo hit;exit 1;fi"]}),
    );
    let m = &r["minimization"];
    assert_eq!(m["granularity"], "line", "{r}");
    assert_eq!(m["locations"][0]["work"]["source"], "worktree");
    let base = &m["locations"][0]["base"];
    assert_eq!(base["source"], "previous");
    let why = call(
        "layr_why",
        json!({"cwd":t.root,"path":"demo","rev":base["rev"],"start_line":base["start_line"],"end_line":base["end_line"]}),
    );
    let origin = &base["origins"][0];
    assert!(origin["utc"].as_str().unwrap().ends_with('Z'));
    assert_eq!(why["origins"][0]["oid"], origin["oid"], "{why}");
}

#[test]
fn rejected_text_pairs_do_not_spend_the_budget_of_later_files() {
    let t = Fixture::new();
    let a = "a".repeat(1_500_000);
    let b = "b".repeat(400_000);
    t.write("a", &format!("off\n{a}\n"));
    t.write("b", &format!("off\n{b}\n"));
    t.snap();
    t.write("a", &format!("on\n{a}\n"));
    t.write("b", &format!("on\n{b}\n"));
    let v = t.run(&["--minimize", "hit", "--", "sh", "-c", "if grep -qx on a && grep -qx on b;then echo hit;exit 1;fi"]);
    let m = &v["minimization"];
    assert_eq!(m["whole_files"], json!(["a"]), "{m}");
    assert_eq!(m["locations"][0]["path"], "b");
    assert_eq!(m["granularity"], "line");
    assert_eq!(m["diff_omitted"], true);
}

#[test]
fn repeated_insertion_does_not_name_the_previous_author() {
    let t = Fixture::new();
    t.write("a", "a\n");
    let out = t.cli().args(["snap", "-m", "base"]).output().unwrap();
    let start = serde_json::from_slice::<Value>(&out.stdout).unwrap();
    for text in ["b\na\n", "a\nb\na\n", "a\na\n"] {
        t.write("a", text);
        t.snap();
    }
    let v = t.run(&[
        "--compare",
        start[0]["oid"].as_str().unwrap(),
        "--minimize",
        "hit",
        "--",
        "sh",
        "-c",
        "if test $(grep -cx a a) -gt 1;then echo hit;exit 1;fi",
    ]);
    let loc = &v["minimization"]["locations"][0];
    assert_eq!(v["runs"], 4, "{v}");
    assert!(loc["base"].is_null());
    assert_eq!(loc["work"]["origins"][0]["ambiguous"], true, "{v}");
    assert!(loc["work"]["origins"][0]["author"].is_null());
}

#[test]
fn saved_merge_origin_marks_the_integrator_like_why() {
    let t = Fixture::new();
    t.write("a", "good\n");
    let start = serde_json::from_slice::<Value>(&t.cli().args(["snap", "-m", "initial"]).output().unwrap().stdout).unwrap();
    assert!(t.cli().args(["fork", "feat"]).status().unwrap().success());
    let feat = t.root.with_file_name("feat");
    fs::write(feat.join("a"), "bad\n").unwrap();
    assert!(
        t.cli().current_dir(&feat).env("LAYR_AUTHOR_NAME", "Maker").args(["snap", "-m", "feature"]).status().unwrap().success()
    );
    t.write("other", "independent");
    t.snap();
    assert!(t.cli().env("LAYR_AUTHOR_NAME", "Integrator").args(["merge", "feat"]).status().unwrap().success());
    let v = t.run(&[
        "--compare",
        start[0]["oid"].as_str().unwrap(),
        "--minimize",
        "hit",
        "--",
        "sh",
        "-c",
        "if grep -qx bad a;then echo hit;exit 1;fi",
    ]);
    let origin = &v["minimization"]["locations"][0]["work"]["origins"][0];
    assert_eq!(origin["merge"], true, "{v}");
    let why = serde_json::from_slice::<Value>(&t.cli().args(["why", "-L", "1", "a"]).output().unwrap().stdout).unwrap();
    for key in ["oid", "author", "merge", "timestamp"] {
        assert_eq!(origin[key], why["origins"][0][key]);
    }
}

#[test]
fn repeated_delimiters_preserve_the_origin_of_a_fresh_block() {
    let t = Fixture::new();
    t.write("a", "old {\n}\nanchor\n");
    let start = serde_json::from_slice::<Value>(&t.cli().args(["snap", "-m", "initial"]).output().unwrap().stdout).unwrap();
    t.write("a", "old {\n}\nanchor\nnew {\n}\n");
    let change = serde_json::from_slice::<Value>(&t.cli().args(["snap", "-m", "addition"]).output().unwrap().stdout).unwrap();
    let v = t.run(&[
        "--compare",
        start[0]["oid"].as_str().unwrap(),
        "--minimize",
        "hit",
        "--",
        "sh",
        "-c",
        "if grep -q new a && test $(grep -cx '}' a) -gt 1;then echo hit;exit 1;fi",
    ]);
    let origin = &v["minimization"]["locations"][0]["work"]["origins"][0];
    assert_eq!(origin["oid"], change[0]["oid"], "{v}");
    assert_eq!(origin["end_line"], 5);
}

#[test]
fn moved_lines_inherited_from_before_the_base_have_no_new_author() {
    let t = Fixture::new();
    t.write("a", "b\na\n");
    t.snap();
    t.write("other", "revision");
    let base = serde_json::from_slice::<Value>(&t.cli().args(["snap", "-m", "base"]).output().unwrap().stdout).unwrap();
    t.write("a", "b\na\nb\n");
    t.snap();
    t.write("a", "a\nb\n");
    t.snap();
    let v = t.run(&[
        "--compare",
        base[0]["oid"].as_str().unwrap(),
        "--minimize",
        "hit",
        "--",
        "sh",
        "-c",
        "if test $(tr -d '\\n' < a) = ab;then echo hit;exit 1;fi",
    ]);
    let m = &v["minimization"];
    assert_eq!(m["status"], "one_minimal", "{v}");
    let moved =
        m["locations"].as_array().unwrap().iter().find(|loc| loc["work"]["start_line"] == 1).unwrap_or_else(|| panic!("{m}"));
    assert_eq!(moved["work"]["origins"][0]["ambiguous"], true, "{m}");
}

#[test]
fn shared_origins_on_diverged_lines_are_checked_per_span_even_after_a_merge() {
    let t = Fixture::new();
    t.write("a", "a\n");
    t.snap();
    assert!(t.cli().args(["fork", "base"]).status().unwrap().success());
    let other = t.root.with_file_name("base");
    fs::write(other.join("other"), "revision").unwrap();
    assert!(t.cli().current_dir(&other).args(["snap", "-m", "independent"]).status().unwrap().success());
    for text in ["b\na\n", "a\nb\na\n", "a\na\nfresh\n"] {
        t.write("a", text);
        t.snap();
    }
    let check = || {
        let v = t.run(&[
            "--compare",
            "base",
            "--minimize",
            "hit",
            "--",
            "sh",
            "-c",
            "if test $(grep -cx a a) -gt 1 && grep -q fresh a;then echo hit;exit 1;fi",
        ]);
        let work = &v["minimization"]["locations"][0]["work"];
        let spans = &work["origins"];
        assert_eq!(spans[0], json!({"start_line":2,"end_line":2,"ambiguous":true}), "{v}");
        assert_eq!(spans[1]["start_line"], 3, "{v}");
        assert!(spans[1]["author"].is_string(), "{v}");
    };
    check();
    assert!(t.cli().args(["merge", "base"]).status().unwrap().success());
    check();
}

#[test]
fn a_line_absent_from_the_comparison_base_can_have_an_older_origin() {
    let t = Fixture::new();
    t.write("a", "bad\n");
    let start = serde_json::from_slice::<Value>(&t.cli().args(["snap", "-m", "initial"]).output().unwrap().stdout).unwrap();
    assert!(t.cli().args(["fork", "base"]).status().unwrap().success());
    let other = t.root.with_file_name("base");
    fs::write(other.join("a"), "fixed\n").unwrap();
    assert!(t.cli().current_dir(&other).args(["snap", "-m", "repair"]).status().unwrap().success());
    t.write("other", "revision");
    t.snap();
    let v = t.run(&["--compare", "base", "--minimize", "hit", "--", "sh", "-c", "if grep -qx bad a;then echo hit;exit 1;fi"]);
    assert_eq!(v["minimization"]["locations"][0]["work"]["origins"][0]["oid"], start[0]["oid"], "{v}");
}

#[test]
fn cargo_completion_does_not_hide_malformed_diagnostics() {
    let t = Fixture::new();
    t.write(
        "output",
        r#"    Checking project
{"reason":"compiler-message","message":{"level":"error","message":"malformed","spans":false}}
[]
{"reason":"build-\u0066inished","success":true}
"#,
    );
    t.snap();
    let result = t.run(&["--compare", "HEAD", "--", "cat", "output"]);
    let d = &result["diagnostics"];
    assert_eq!(d["unclassified"], json!({"base":2,"current":2}));
    assert!(d["warning"].is_string());
}

#[test]
fn diagnostic_samples_are_bounded_but_totals_include_duplicates() {
    let t = Fixture::new();
    let line = |name: &str| {
        json!({
            "$message_type":"diagnostic","level":"error","message":name,
            "spans":[{"is_primary":true,"file_name":"././input","line_start":1,"line_end":1,
                       "column_start":1,"column_end":2,"text":[{"text":"x"}]}],"children":[]
        })
        .to_string()
            + "\n"
    };
    t.write("input", "x\n");
    t.write("log", &(line("old").repeat(25) + &line("gone").repeat(15)));
    t.snap();
    t.write("log", &(line("old").repeat(28) + &line("new").repeat(30)));
    let v = t.run(&["--compare", "HEAD", "--", "cat", "log"]);
    let d = &v["diagnostics"];
    for (key, n, cap) in [("new", 33, 30), ("existing", 25, 12), ("not_seen", 15, 12)] {
        assert_eq!(d[format!("{key}_count")], n);
        assert_eq!(d[key].as_array().unwrap().len(), cap);
    }
    assert!(d["warning"].is_null());
}

#[test]
fn sparse_probe_matches_a_fresh_snapshot_relative_to_head() {
    let t = Fixture::new();
    t.write("a", "base");
    t.write("b", "base");
    t.snap();
    let repo = layr_core::Repo::open(&t.home, "demo").unwrap();
    let rev = || repo.get_line("main").unwrap().unwrap().layer_heads["main"].clone();
    let base = rev();
    t.write("a", "saved");
    t.write("b", "saved");
    t.write("c", "saved");
    t.snap();
    t.write("a", "dirty");
    t.write("d", "dirty");
    let delta = layr_core::run_delta::RunDelta::capture(&repo, "main", &base, false).unwrap();
    let original = delta.input(&[]).unwrap();
    assert_eq!(original.dirty_paths, ["a", "b", "c"]);
    let complete = delta.input(delta.paths()).unwrap();
    assert_eq!(complete.dirty_paths, ["a", "d"]);
    assert_eq!(complete.tree_id, repo.capture_work_tree("main", &rev()).unwrap().tree_id);

    // Take only a partially edited A and the saved B. C and D stay absent.
    let subset = delta.input_with(&["a".into(), "b".into()], &[("a".into(), b"partial".to_vec())].into()).unwrap();
    assert_eq!(subset.dirty_paths, ["a", "c"]);
    t.write("a", "partial");
    fs::remove_file(t.root.join("c")).unwrap();
    fs::remove_file(t.root.join("d")).unwrap();
    assert_eq!(subset.tree_id, repo.capture_work_tree("main", &rev()).unwrap().tree_id);
    let mut run = repo.get_line("main").unwrap().unwrap();
    let root = t.home.join("probe");
    run.mount_kind = "ephemeral".into();
    run.path = root.to_str().unwrap().into();
    repo.materialize_line_layers(&run).unwrap();
    repo.apply_work_tree(&run, &subset).unwrap();
    assert_eq!(fs::read(root.join("a")).unwrap(), b"partial");
    assert_eq!(fs::read(root.join("b")).unwrap(), b"saved");
    assert!(!root.join("c").exists() && !root.join("d").exists());
}

#[test]
fn nested_workspace_does_not_pick_a_shadow_file_in_the_package() {
    let t = Fixture::new();
    fs::create_dir_all(t.root.join("inner/a/src")).unwrap();
    fs::create_dir_all(t.root.join("inner/a/a/src")).unwrap();
    t.write("inner/Cargo.toml", "[workspace]\nmembers=['a']\nresolver='2'\n");
    t.write("inner/a/Cargo.toml", "[package]\nname='a'\nversion='1.0.0'\nedition='2024'\n");
    t.write("inner/a/src/lib.rs", "pub fn f() { missing(); }\n");
    t.write("inner/a/a/src/lib.rs", "pub fn unrelated() {}\n");
    t.snap();
    let v = t.run(&["--compare", "HEAD", "--", "cargo", "check", "--offline", "--manifest-path", "inner/Cargo.toml"]);
    assert_eq!(v["diagnostics"]["existing"][0]["path"], "inner/a/src/lib.rs", "{v}");
}

#[test]
#[cfg(unix)]
fn intermediate_trials_preserve_declared_tool_setup() {
    use std::os::unix::fs::PermissionsExt;
    let t = Fixture::new();
    let tools = t.home.join("tools");
    fs::create_dir(&tools).unwrap();
    let probe = tools.join("rustc");
    fs::write(&probe, "#!/bin/sh\n: > ready\necho fixture\n").unwrap();
    fs::set_permissions(probe, fs::Permissions::from_mode(0o755)).unwrap();
    t.write(
        "layr.toml",
        r#"[checks.pair]
tools = ["rustc"]
command = "if test -f a && (test -f b || ! test -f ready); then echo target; exit 1; fi"
"#,
    );
    t.snap();
    t.write("a", "A");
    t.write("b", "B");
    let path =
        std::env::join_paths(std::iter::once(tools).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap()))).unwrap();
    let reply = t.cli().env("PATH", path).args(["run", "--check", "pair", "--minimize", "target"]).output().unwrap();
    let v: Value = serde_json::from_slice(&reply.stdout).unwrap();
    assert_eq!(v["minimization"]["paths"], json!(["a", "b"]), "{v}");
}
