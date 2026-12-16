use crate::{ActionCache, ActionExecCtx, ActionLookupOutcome, RustcActionCache, RustcExecCtx, RustcLookupOutcome};
use anyhow::Result;
use layr_core::Repo;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn workspace() -> Result<(Repo, PathBuf)> {
    let dir = std::env::temp_dir().join(format!("layr-response-{}", rand::random::<u64>()));
    fs::create_dir(&dir)?;
    Ok((Repo::init(&dir, "demo")?, dir))
}

fn compile(args: &[String], cwd: &Path) -> Result<()> {
    let status = Command::new(&args[0]).args(&args[1..]).current_dir(cwd).status()?;
    assert!(status.success(), "failed to compile {args:?}");
    Ok(())
}

fn cached_compile(repo: &Repo, cwd: &Path, args: &[String]) -> Result<()> {
    let ctx = ActionExecCtx { cwd: cwd.to_owned(), ..ActionExecCtx::from_current_process() };
    match ActionCache::lookup_in_ctx(&repo.pool, &repo.db, args, &ctx, None)? {
        ActionLookupOutcome::Miss(miss) => {
            compile(args, cwd)?;
            assert!(ActionCache::store_prepared(&repo.pool, &repo.db, &miss)?.is_some());
        }
        ActionLookupOutcome::Hit { .. } => {}
        ActionLookupOutcome::Passthrough { reason } => panic!("expected cacheable response file: {reason}"),
    }
    Ok(())
}

fn cc_args(compiler: &str, flags: &str, response: bool) -> Vec<String> {
    if response {
        vec![compiler.into(), "@flags.rsp".into()]
    } else {
        std::iter::once(compiler).chain(flags.split_whitespace()).map(String::from).collect()
    }
}

#[test]
fn cc_expands_before_flag_values_and_tracks_depfile_mode() -> Result<()> {
    if Command::new("cc").arg("--version").output().is_err() {
        return Ok(());
    }
    let (repo, cwd) = workspace()?;
    let ctx = ActionExecCtx { cwd: cwd.clone(), ..ActionExecCtx::from_current_process() };
    let args = ["cc", "-D", "@defines", "@compile.rsp"].map(String::from);
    let lookup = || ActionCache::lookup_in_ctx(&repo.pool, &repo.db, &args, &ctx, None);
    let defines = cwd.join("defines");
    let rsp = cwd.join("compile.rsp");
    let dep = cwd.join("output.d");
    fs::create_dir(cwd.join("sys"))?;
    fs::write(cwd.join("sys/example.h"), "#define BASE 100\n")?;
    fs::write(cwd.join("main.c"), "#include <example.h>\nint result = BASE + VALUE;\n")?;
    fs::write(&defines, "VALUE=1")?;
    let flags = "-c\tmain.c\r\n-isystem sys -MMD -MF output.d -o output.o";
    fs::write(&rsp, flags)?;

    let ActionLookupOutcome::Miss(miss) = lookup()? else { panic!("expected first compile") };
    let miss = serde_json::from_slice(&serde_json::to_vec(&miss)?)?;
    compile(&args, &cwd)?;
    // A daemon miss may cross a rewrite between lookup and store.
    fs::write(&defines, "VALUE=2")?;
    assert!(ActionCache::store_prepared(&repo.pool, &repo.db, &miss)?.is_none());
    fs::write(&defines, "VALUE=1")?;
    assert!(ActionCache::store_prepared(&repo.pool, &repo.db, &miss)?.is_some());

    fs::remove_file(&dep)?;
    fs::remove_file(cwd.join("output.o"))?;
    assert!(matches!(lookup()?, ActionLookupOutcome::Hit { .. }));
    assert!(cwd.join("output.o").is_file());
    assert!(!fs::read_to_string(&dep)?.contains("example.h"));
    // Response files share preprocessed objects with plain commands in either order,
    // but never read or seed a direct manifest.
    let plain = format!("-D VALUE=1 {flags}");
    let argv = cc_args("cc", &plain, false);
    cached_compile(&repo, &cwd, &argv)?;
    assert_eq!(ActionCache::stats(&repo.db)?.direct_hits, 0);
    cached_compile(&repo, &cwd, &argv)?;
    assert_eq!(ActionCache::stats(&repo.db)?.direct_hits, 1);
    assert!(matches!(lookup()?, ActionLookupOutcome::Hit { .. }));
    assert_eq!(ActionCache::stats(&repo.db)?.direct_hits, 1);

    // Reuse the same object, but -MD needs a new dependency list with system includes.
    fs::write(&rsp, flags.replace("-MMD", "-MD"))?;
    assert!(matches!(lookup()?, ActionLookupOutcome::Hit { .. }));
    assert!(fs::read_to_string(&dep)?.contains("example.h"));
    assert_eq!(ActionCache::stats(&repo.db)?.direct_hits, 1);

    // Check compiler-specific phony rules and target spelling on a direct hit.
    fs::write(&rsp, flags.replace("-MMD", "-MD -MP -MT custom"))?;
    assert!(matches!(lookup()?, ActionLookupOutcome::Hit { .. }));
    compile(&args, &cwd)?;
    let expected = fs::read(&dep)?;
    let argv = cc_args("cc", &plain.replace("-MMD", "-MD -MP -MT custom"), false);
    cached_compile(&repo, &cwd, &argv)?;
    fs::remove_file(&dep)?;
    cached_compile(&repo, &cwd, &argv)?;
    assert_eq!(fs::read(&dep)?, expected);
    assert_eq!(ActionCache::stats(&repo.db)?.direct_hits, 2);
    fs::write(&defines, "VALUE=2")?;
    assert!(matches!(lookup()?, ActionLookupOutcome::Miss(_)));

    for invalid in ["'VALUE=2'", "VALUE=\\2", "@nested", "VALUE=2\0", "\u{feff}VALUE=2", "VALUE=2\x0c"] {
        fs::write(&defines, invalid)?;
        assert!(matches!(lookup()?, ActionLookupOutcome::Passthrough { .. }), "{invalid:?}");
    }
    fs::remove_file(&defines)?;
    assert!(matches!(lookup()?, ActionLookupOutcome::Passthrough { .. }));
    fs::write(&defines, "VALUE=2")?;
    for invalid in [
        "-MF output.d", "-MMD -MF -", "-MMD -MD", "-MG", "-Wp,-MMD,other.d",
        "-Wa,--noexecstack", "-g -gsplit-dwarf", "-gsplit-dwarf=split", "-fsyntax-only", "-fstack-usage",
        "-ftime-trace", "-fsave-optimization-record", "-foptimization-record-file=report.yaml",
    ] {
        fs::write(&rsp, format!("-c main.c -o output.o -isystem sys {invalid}"))?;
        assert!(matches!(lookup()?, ActionLookupOutcome::Passthrough { .. }), "{invalid:?}");
    }
    drop(repo);
    fs::remove_dir_all(cwd)?;
    Ok(())
}

#[test]
fn rustc_preserves_literal_lines_and_validates_transitive_inputs() -> Result<()> {
    let (repo, cwd) = workspace()?;
    let ctx = RustcExecCtx { cwd: cwd.clone(), ..RustcExecCtx::from_current_process() };
    let args = ["rustc", "@args/compile.rsp", "--cfg", "@feature"].map(String::from);
    let lookup = || RustcActionCache::lookup_in_ctx(&repo.pool, &repo.db, &args, &ctx, None);
    let feature = cwd.join("feature");
    let rsp = cwd.join("args/compile.rsp");
    let src = cwd.join("lib src.rs");
    let data = cwd.join("data.txt");
    let metadata = cwd.join("out/libsample.rmeta");
    fs::create_dir(cwd.join("args"))?;
    fs::create_dir(cwd.join("out"))?;
    fs::write(&data, "first")?;
    fs::write(&src, "pub const A: &str = include_str!(\"data.txt\");\n")?;
    fs::write(&feature, "feature=\"one two\"\n")?;
    let flags = "--crate-name\r\nsample\r\n--crate-type=rlib\n--emit=dep-info,metadata\n--out-dir\nout\nlib src.rs";
    fs::write(&rsp, flags)?;

    let RustcLookupOutcome::Miss(miss) = lookup()? else { panic!("expected first compile") };
    let miss = serde_json::from_slice(&serde_json::to_vec(&miss)?)?;
    compile(&args, &cwd)?;
    fs::write(&feature, "feature=\"two two\"\n")?;
    assert!(RustcActionCache::store_prepared(&repo.pool, &repo.db, &miss)?.is_none());
    fs::write(&feature, "feature=\"one two\"\n")?;
    assert!(RustcActionCache::store_prepared(&repo.pool, &repo.db, &miss)?.is_some());

    let original = fs::read(&metadata)?;
    fs::remove_file(&metadata)?;
    assert!(matches!(lookup()?, RustcLookupOutcome::Hit { .. }));
    assert_eq!(fs::read(&metadata)?, original);
    fs::write(&feature, "feature=\"two two\"\n")?;
    assert!(matches!(lookup()?, RustcLookupOutcome::Miss(_)));
    fs::write(&feature, "feature=\"one two\"\n")?;
    fs::write(&data, "other")?;
    assert!(matches!(lookup()?, RustcLookupOutcome::Miss(_)));
    for option in [
        "-Cincremental=inc", "-Csplit-debuginfo=unpacked", "--codegen=split_debuginfo=packed",
        "-C\nsave-temps", "-Clink-arg=-Wl,-Map,output.map", "-gCsplit-debuginfo=unpacked",
        "-OCextra-filename=-new", "-Whelp", "--warn=help", "--allow\nhelp",
        "-Ctarget-cpu=help", "--codegen=target_feature=help", "-C\ntarget_cpu=help",
        "-Cpasses=list", "-Cllvm-args=--help", "--extern\nhelper", "--extern=helper",
        "-Lout", "-L\nnative=out", "-lstatic=helper",
    ] {
        fs::write(&rsp, format!("{flags}\n{option}\n"))?;
        assert!(matches!(lookup()?, RustcLookupOutcome::Passthrough), "{option}");
    }
    drop(repo);
    fs::remove_dir_all(cwd)?;
    Ok(())
}

#[test]
fn cc_system_header_edits_invalidate_mmd_response_compiles() -> Result<()> {
    for compiler in ["clang", "gcc"] {
        if Command::new(compiler).arg("--version").output().is_err() {
            continue;
        }
        let flags = "-c test.c -o result.o -MMD -MF result.d -isystem incl";
        for response in [true, false] {
            let args = cc_args(compiler, flags, response);
            let (repo, cwd) = workspace()?;
            fs::create_dir(cwd.join("incl"))?;
            fs::write(cwd.join("test.c"), "#include <test.h>\nint main(void) { return DATA; }\n")?;
            fs::write(cwd.join("flags.rsp"), flags)?;
            for value in [1, 2, 2] {
                fs::write(cwd.join("incl/test.h"), format!("#define DATA {value}\n"))?;
                cached_compile(&repo, &cwd, &args)?;
                assert!(!fs::read_to_string(cwd.join("result.d"))?.contains("test.h"));
                compile(&[compiler, "result.o", "-o", "test"].map(String::from), &cwd)?;
                assert_eq!(Command::new(cwd.join("test")).status()?.code(), Some(value), "{compiler}");
            }
            let stats = ActionCache::stats(&repo.db)?;
            assert_eq!((stats.misses, stats.hits, stats.direct_hits), (2, 1, u64::from(!response)));
            drop(repo);
            fs::remove_dir_all(cwd)?;
        }
    }
    Ok(())
}

#[test]
fn rustc_never_uses_an_old_depfile_for_link_only_builds() -> Result<()> {
    let (repo, cwd) = workspace()?;
    let ctx = RustcExecCtx { cwd: cwd.clone(), ..RustcExecCtx::from_current_process() };
    let args = ["rustc", "@args.rsp"].map(String::from);
    let lookup = || RustcActionCache::lookup_in_ctx(&repo.pool, &repo.db, &args, &ctx, None);
    let src = cwd.join("rs.rs");
    fs::create_dir(cwd.join("out"))?;
    fs::write(&src, "fn main() {}\n")?;
    compile(&["rustc", "--crate-name", "foo", "--out-dir", "out", "--emit=dep-info", "rs.rs"].map(String::from), &cwd)?;
    fs::write(&src, r#"fn main() { println!("{}", include_str!("data.txt")); }"#)?;
    let rsp = cwd.join("args.rsp");
    let flags = "--crate-name\nfoo\n--out-dir\nout\n--emit=link\nrs.rs";
    fs::write(&rsp, flags)?;
    for expected in ["one", "two"] {
        fs::write(cwd.join("data.txt"), expected)?;
        match lookup()? {
            RustcLookupOutcome::Miss(miss) => {
                compile(&args, &cwd)?;
                RustcActionCache::store_prepared(&repo.pool, &repo.db, &miss)?;
            }
            RustcLookupOutcome::Hit { .. } => {}
            RustcLookupOutcome::Passthrough => compile(&args, &cwd)?,
        }
        let output = Command::new(cwd.join("out/foo")).output()?;
        assert_eq!(String::from_utf8(output.stdout)?.trim(), expected);
    }
    assert_eq!(RustcActionCache::stats(&repo.db)?.passthroughs, 2);

    fs::write(&rsp, flags.replace("link", "link,dep-info=out/selected.d"))?;
    let RustcLookupOutcome::Miss(miss) = lookup()? else { panic!("expected first compile") };
    compile(&args, &cwd)?;
    fs::remove_file(cwd.join("out/selected.d"))?;
    assert!(RustcActionCache::store_prepared(&repo.pool, &repo.db, &miss)?.is_none());

    // rustc accepts underscore spellings. Only the matching .d describes
    // this invocation, even if an old foo.d and binary are still present.
    fs::write(&rsp, flags.replace("link", "link,dep-info\n-Cextra_filename=-new"))?;
    let RustcLookupOutcome::Miss(miss) = lookup()? else { panic!("expected renamed compile") };
    compile(&args, &cwd)?;
    assert!(RustcActionCache::store_prepared(&repo.pool, &repo.db, &miss)?.is_some());
    for name in ["foo-new", "foo-new.d"] { fs::remove_file(cwd.join("out").join(name))?; }
    assert!(matches!(lookup()?, RustcLookupOutcome::Hit { .. }));
    assert!(cwd.join("out/foo-new").is_file() && cwd.join("out/foo-new.d").is_file());

    // A dep-info-only action must never bundle a previous binary or unrelated .d.
    fs::write(&rsp, flags.replace("link", "dep-info=out/selected.d"))?;
    let RustcLookupOutcome::Miss(miss) = lookup()? else { panic!("expected dep-info compile") };
    compile(&args, &cwd)?;
    assert!(RustcActionCache::store_prepared(&repo.pool, &repo.db, &miss)?.is_some());
    fs::remove_file(cwd.join("out/selected.d"))?;
    fs::remove_file(cwd.join("out/foo"))?;
    fs::remove_file(cwd.join("out/foo.d"))?;
    assert!(matches!(lookup()?, RustcLookupOutcome::Hit { .. }));
    assert!(cwd.join("out/selected.d").is_file());
    assert!(!cwd.join("out/foo.d").exists());
    assert!(!cwd.join("out/foo").exists());

    // rustc's dep-info can name a different link target for -o with library outputs.
    for opts in [
        "--crate-type=lib\n--emit=metadata,dep-info,link\n-o\nout/tool.xyz",
        "--out-dir=out\n--emit=link,dep-info,dep-info=out/other.d",
        "--out-dir=out\n--emit=link,dep-info=-",
    ] {
        fs::write(&rsp, format!("--crate-name=foo\n{opts}\nrs.rs"))?;
        assert!(matches!(lookup()?, RustcLookupOutcome::Passthrough), "{opts:?}");
    }
    drop(repo);
    fs::remove_dir_all(cwd)?;
    Ok(())
}

#[test]
fn cc_direct_manifests_are_local_even_with_remapped_debug_directories() -> Result<()> {
    if Command::new("clang").arg("--version").output().is_err() {
        return Ok(());
    }
    let flags = "-c source.c -o result.o -fdebug-compilation-dir=. -isystem sys -MMD -MF result.d";
    for response in [true, false] {
        let args = cc_args("clang", flags, response);
        let (repo, root) = workspace()?;
        for line in ["main", "second"] {
            let cwd = root.join(line);
            fs::create_dir_all(cwd.join("sys"))?;
            fs::write(cwd.join("source.c"), "#include <code.h>\nint main(void) { return CODE; }\n")?;
            fs::write(cwd.join("flags.rsp"), flags)?;
        }
        // Returning to identical preprocessed output in second can share main's object.
        // A subsequent direct hit for plain argv must use the manifest built in second.
        for (line, value) in [("main", 1), ("second", 2), ("second", 1), ("second", 1)] {
            let cwd = root.join(line);
            fs::write(cwd.join("sys/code.h"), format!("#define CODE {value}\n"))?;
            cached_compile(&repo, &cwd, &args)?;
            compile(&["clang", "result.o", "-o", "result"].map(String::from), &cwd)?;
            assert_eq!(Command::new(cwd.join("result")).status()?.code(), Some(value), "{line}");
        }
        let stats = ActionCache::stats(&repo.db)?;
        assert_eq!((stats.misses, stats.hits, stats.direct_hits), (2, 2, u64::from(!response)));
        // A flag-looking -I argument does not remap DWARF paths. The two
        // preprocessed sources now agree, but these objects must remain local.
        let local = flags.replace("-fdebug", "-g -I -fdebug");
        let argv = cc_args("clang", &local, response);
        for line in ["main", "second"] {
            let cwd = root.join(line);
            fs::write(cwd.join("flags.rsp"), &local)?;
            cached_compile(&repo, &cwd, &argv)?;
        }
        assert_eq!(ActionCache::stats(&repo.db)?.misses, 4);
        drop(repo);
        fs::remove_dir_all(root)?;
    }
    Ok(())
}

#[test]
fn cc_new_user_header_can_shadow_an_earlier_isystem_argument() -> Result<()> {
    for compiler in ["clang", "gcc"] {
        if Command::new(compiler).arg("--version").output().is_err() {
            continue;
        }
        let flags = "-c source.c -o result.o -isystem sys -I local -MMD -MF result.d";
        for response in [true, false] {
            let args = cc_args(compiler, flags, response);
            let (repo, cwd) = workspace()?;
            fs::create_dir(cwd.join("sys"))?;
            fs::create_dir(cwd.join("local"))?;
            fs::write(cwd.join("source.c"), "#include <code.h>\nint main(void) { return CODE; }\n")?;
            fs::write(cwd.join("flags.rsp"), flags)?;
            for (dir, value) in [("sys", 1), ("local", 2)] {
                fs::write(cwd.join(dir).join("code.h"), format!("#define CODE {value}\n"))?;
                cached_compile(&repo, &cwd, &args)?;
                compile(&[compiler, "result.o", "-o", "result"].map(String::from), &cwd)?;
                assert_eq!(Command::new(cwd.join("result")).status()?.code(), Some(value), "{compiler}");
            }
            assert!(fs::read_to_string(cwd.join("result.d"))?.contains("local/code.h"));
            drop(repo);
            fs::remove_dir_all(cwd)?;
        }
    }
    Ok(())
}

#[test]
fn cc_optional_header_appearance_invalidates_transitive_has_include() -> Result<()> {
    if Command::new("cc").arg("--version").output().is_err() {
        return Ok(());
    }
    let flags = "-c source.c -o result.o -MMD -MF result.d";
    for response in [true, false] {
        let args = cc_args("cc", flags, response);
        let (repo, cwd) = workspace()?;
        fs::write(cwd.join("flags.rsp"), flags)?;
        fs::write(cwd.join("source.c"), "#include \"helper.h\"\nint main(void) { return CODE; }\n")?;
        fs::write(
            cwd.join("helper.h"),
            "#if __has_include(\"optional.h\")\n#include \"optional.h\"\n#else\n#define CODE 1\n#endif\n",
        )?;
        for value in [1, 2, 2] {
            if value == 2 {
                fs::write(cwd.join("optional.h"), "#define CODE 2\n")?;
            }
            cached_compile(&repo, &cwd, &args)?;
            compile(&["cc", "result.o", "-o", "result"].map(String::from), &cwd)?;
            assert_eq!(Command::new(cwd.join("result")).status()?.code(), Some(value));
        }
        let stats = ActionCache::stats(&repo.db)?;
        assert_eq!((stats.misses, stats.hits, stats.direct_hits), (2, 1, 0));
        drop(repo);
        fs::remove_dir_all(cwd)?;
    }
    Ok(())
}

#[test]
fn cc_language_selection_applies_only_to_following_inputs() -> Result<()> {
    for compiler in ["clang", "gcc"] {
        if Command::new(compiler).arg("--version").output().is_err() { continue; }
        for response in [true, false] {
            let (repo, cwd) = workspace()?;
            fs::write(cwd.join("source.c"), "#ifdef __cplusplus\n#define CODE 2\n#else\n#define CODE 1\n#endif\nint main(void) { return CODE; }\n")?;
            for (input, expected) in [("-x c++ source.c", 2), ("source.c -x c++", 1)] {
                let flags = format!("-c {input} -o result.o -MMD -MF result.d");
                fs::write(cwd.join("flags.rsp"), &flags)?;
                let args = cc_args(compiler, &flags, response);
                cached_compile(&repo, &cwd, &args)?;
                cached_compile(&repo, &cwd, &args)?;
                compile(&[compiler, "result.o", "-o", "result"].map(String::from), &cwd)?;
                assert_eq!(Command::new(cwd.join("result")).status()?.code(), Some(expected), "{compiler} {input}");
            }
            drop(repo);
            fs::remove_dir_all(cwd)?;
        }
    }
    Ok(())
}

#[test]
fn recorded_command_lines_keep_output_arguments_in_the_object_key() -> Result<()> {
    for compiler in ["clang", "clang++"] {
        if !Command::new(compiler).arg("--version").output().is_ok_and(|o| o.status.success()) {
            return Ok(());
        }
    }
    let (repo, cwd) = workspace()?;
    fs::write(cwd.join("main.cc"), "int main() { return 1; }\n")?;
    for response in [true, false] {
        for name in ["first", "second"] {
            let flags = format!("-frecord-command-line -c main.cc -o {name}.o -MMD -MF {name}.d");
            fs::write(cwd.join("flags.rsp"), &flags)?;
            for compiler in ["clang", "clang++"] {
                let args = cc_args(compiler, &flags, response);
                cached_compile(&repo, &cwd, &args)?;
                let out = cwd.join(format!("{name}.o"));
                let actual = fs::read(&out)?;
                compile(&args, &cwd)?;
                assert!(actual == fs::read(out)?, "{compiler}, {name}, response={response}");
            }
        }
    }
    drop(repo);
    fs::remove_dir_all(cwd)?;
    Ok(())
}

#[test]
fn preprocessed_hits_keep_source_and_header_columns() -> Result<()> {
    if !Command::new("clang++").arg("--version").output().is_ok_and(|o| o.status.success()) {
        return Ok(());
    }
    let (repo, cwd) = workspace()?;
    fs::create_dir(cwd.join("sys"))?;
    let flags = "-O2 -std=c++20 -isystem sys -MMD -c main.cc -o result.o";
    fs::write(cwd.join("flags.rsp"), flags)?;
    let args = cc_args("clang++", flags, true);
    for source in ["main.cc", "sys/code.h"] {
        fs::write(cwd.join("main.cc"), "#include <code.h>\n")?;
        for spaces in [" ", "      "] {
            fs::write(cwd.join(source), format!("int f() {{ return{spaces}__builtin_COLUMN(); }}\n"))?;
            cached_compile(&repo, &cwd, &args)?;
            let cached = fs::read(cwd.join("result.o"))?;
            compile(&args, &cwd)?;
            assert!(cached == fs::read(cwd.join("result.o"))?, "{source} {spaces:?}");
        }
    }
    drop(repo);
    fs::remove_dir_all(cwd)?;
    Ok(())
}

mod depfile_proptests {
    use crate::cache_common::{
        find_makefile_rule_colon, find_ninja_rule_colon, tokenize_makefile_prereqs,
    };
    use proptest::prelude::*;

    fn escape_ninja_depfile_token(raw: &str) -> String {
        let mut out = String::with_capacity(raw.len() + 4);
        let bytes = raw.as_bytes();
        for (i, &b) in bytes.iter().enumerate() {
            match b {
                b'$' if i > 0 && bytes[i - 1] == b'\\' => out.push('$'),
                b'$' => out.push_str("$$"),
                b' ' => {
                    let mut bs = 0usize;
                    let mut j = i;
                    while j > 0 && bytes[j - 1] == b'\\' { bs += 1; j -= 1; }
                    for _ in 0..bs { out.push('\\'); }
                    out.push_str("\\ ");
                }
                b'#' => out.push_str("\\#"),
                _ => out.push(b as char),
            }
        }
        out
    }

    fn ninja_dep_token_strategy() -> impl Strategy<Value = String> {
        "[a-zA-Z0-9_./$#\\\\ -]{1,20}".prop_filter("valid depfile path", |s| {
            !s.is_empty()
                && !s.ends_with(':')
                && !s.ends_with('\\')
                && !s.starts_with(' ')
                && !s.ends_with(' ')
                && !s.contains("  ")
        })
    }

    proptest! {
        #[test]
        fn ninja_depfile_lexer_roundtrips_multi_token_rules(
            target in "[a-zA-Z0-9_./-]{1,12}",
            deps in prop::collection::vec(ninja_dep_token_strategy(), 1..8),
        ) {
            let escaped: Vec<String> = deps.iter().map(|d| escape_ninja_depfile_token(d)).collect();
            let rule = format!("{target}: {}", escaped.join(" "));
            let colon = find_ninja_rule_colon(&rule).expect("ninja rule colon");
            let mut parsed = Vec::new();
            tokenize_makefile_prereqs(&rule[colon + 1..], true, |tok| parsed.push(tok));
            prop_assert_eq!(parsed, deps);
        }

        #[test]
        fn makefile_depfile_lexer_never_panics_on_arbitrary_input(raw in "\\PC{0,128}") {
            let _ = find_makefile_rule_colon(&raw);
            let _ = find_ninja_rule_colon(&raw);
            let mut n = 0usize;
            tokenize_makefile_prereqs(&raw, true, |_| n += 1);
            tokenize_makefile_prereqs(&raw, false, |_| n += 1);
            prop_assert!(n <= 256);
        }
    }
}
