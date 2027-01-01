//! `clang-cl` / `clang-cl.exe` argument classification, output naming, and `/showIncludes` parsing.
//!
//! All GNU/Clang flags (native `-...` and `/clang:...`) go through the single shared parser in
//! `action_cache.rs`, and Direct Mode reuses `clang.rs` `-v -dI` tracing.

use super::bin_stem_lower;
use crate::cache_common::resolve_under;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub(super) const PIN_WSR: u8 = 1;
pub(super) const PIN_VCT: u8 = 2;
pub(super) const PIN_VCTV: u8 = 4;
pub(super) const PIN_SDK: u8 = 8;
pub(super) const PIN_SDKV: u8 = 16;
pub(super) const PIN_NOSTD: u8 = 32;
pub(super) const PIN_MSVER: u8 = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ShowIncludes {
    All,
    User,
}

impl ShowIncludes {
    pub(super) fn key_tag(self) -> &'static [u8] {
        if self == Self::All { b"all" } else { b"user" }
    }

    pub(super) fn cli_flag(self) -> &'static str {
        if self == Self::All { "/showIncludes" } else { "/showIncludes:user" }
    }
}

pub(super) enum MsvcStep<'a> {
    Compile,
    Show(ShowIncludes),
    Output(&'a str),
    Fi,
    Hazard,
    Unknown,
    Keep(usize, u8),
    Allowed(&'a str),
    NotMsvc,
}

pub(super) fn is_clang_cl_driver(compiler: &str) -> bool {
    let b = bin_stem_lower(compiler);
    b == "clang-cl" || b.starts_with("clang-cl-")
}

pub(super) fn strip_clang_passthrough(arg: &str) -> Option<&str> {
    arg.strip_prefix("/clang:").or_else(|| arg.strip_prefix("-clang:")).filter(|v| !v.is_empty())
}

/// Match `clang-cl`'s `/Fo` naming: append `.obj` when the basename contains no `.`.
pub(super) fn resolve_fo_output(val: &str) -> PathBuf {
    let base = if cfg!(windows) { val.rsplit(['/', '\\']).next() } else { val.rsplit('/').next() };
    if base.unwrap_or(val).contains('.') { PathBuf::from(val) } else { PathBuf::from(format!("{val}.obj")) }
}

fn fo_val(f: &str) -> Option<Option<&str>> {
    let rest = f.strip_prefix("Fo")?;
    let val = rest.strip_prefix(':').unwrap_or(rest);
    Some((!rest.is_empty() && !val.is_empty() && !val.ends_with(['/', '\\'])).then_some(val))
}

/// Extract output path from `clang-cl` argv (joined or colon `/Fo` only, never bare `/Fo`).
pub(super) fn extract_fo_arg(args: &[String]) -> Option<PathBuf> {
    for a in args {
        if a == "--" {
            break;
        }
        if let Some(v) = a.strip_prefix('/').or_else(|| a.strip_prefix('-')).and_then(fo_val) {
            return v.map(resolve_fo_output);
        }
    }
    None
}

/// Allow Direct Mode only when both MSVC toolset and Windows SDK inputs are explicitly pinned.
pub(super) fn direct_pinned(p: u8, env: &BTreeMap<String, String>) -> bool {
    let has = |bit: u8| p & bit != 0;
    if (has(PIN_WSR) && !(has(PIN_VCTV) && has(PIN_SDKV))) || (has(PIN_SDK) && !has(PIN_SDKV)) {
        return false;
    }
    let set = |k: &str| env.get(k).is_some_and(|v| !v.is_empty());
    let vc = (has(PIN_WSR) && has(PIN_VCTV))
        || has(PIN_VCT)
        || set("VCToolsInstallDir")
        || (set("VCINSTALLDIR") && (has(PIN_VCTV) || set("VCToolsVersion")));
    let sdk = (has(PIN_WSR) && has(PIN_SDKV))
        || (has(PIN_SDK) && has(PIN_SDKV))
        || (set("WindowsSdkDir") && set("WindowsSDKVersion"))
        || (set("UniversalCRTSdkDir") && set("UCRTVersion"));
    (vc && sdk)
        || (has(PIN_NOSTD) && (has(PIN_MSVER) || vc))
        || (set("INCLUDE") && !has(PIN_WSR | PIN_VCT | PIN_SDK) && (has(PIN_MSVER) || vc))
}

pub(super) fn extract_show_includes(stderr: &[u8]) -> String {
    String::from_utf8_lossy(stderr).split_inclusive('\n').filter(|l| l.starts_with("Note: including file:")).collect()
}

const HAZARD_EXACT: &[&str] =
    &["ZI", "Zd", "link", "P", "E", "EP", "Zs", "showFilenames", "GL", "GL-", "FC", "doc", "analyze", "d1reportAllClassLayout"];
const HAZARD_PREFIX: &[&str] = &[
    "Yc",
    "Yu",
    "Fp",
    "Fe",
    "Fa",
    "FA",
    "Fm",
    "Tc",
    "Tp",
    "external:env:",
    "sourceDependencies",
    "exportHeader",
    "headerUnit",
    "reference",
    "ifcOutput",
    "ifcSearchDir",
    "experimental:module",
    "fsanitize=address",
    "FR",
    "Fr",
];
const ALLOWED_EXACT: &[&str] = &[
    "MD",
    "MDd",
    "MT",
    "MTd",
    "GR",
    "GR-",
    "GS",
    "GS-",
    "Gs",
    "Gw",
    "Gw-",
    "Gy",
    "Gy-",
    "GF",
    "GF-",
    "GA",
    "Gd",
    "Gr",
    "Gz",
    "Gv",
    "Gregcall",
    "Gregcall4",
    "GX",
    "GX-",
    "guard:cf",
    "guard:cf-",
    "guard:cf,nochecks",
    "guard:ehcont",
    "guard:ehcont-",
    "nologo",
    "TP",
    "TC",
    "utf-8",
    "Brepro",
    "Brepro-",
    "Z7",
    "Zi",
    "FS",
    "RTC1",
    "RTCs",
    "RTCu",
    "RTCsu",
    "RTCus",
    "RTCc",
    "ZH:MD5",
    "ZH:SHA1",
    "ZH:SHA_256",
    "bigobj",
    "permissive",
    "permissive-",
    "X",
    "Zl",
    "Zp",
    "vd0",
    "vd1",
    "vd2",
    "vmb",
    "vmg",
    "vmm",
    "vms",
    "vmv",
    "volatile:iso",
    "volatile:ms",
    "d1nodatetime",
    "d1nodatetime-",
    "d2guardnochecks",
    "d2guardcfgdispatch",
    "d2guardcfgdispatch-",
    "d2epilogunwind",
    "d2epilogunwindrequirev2",
    "J",
    "hotpatch",
    "QIntel-jcc-erratum",
    "Qgather-",
    "Qscatter-",
    "Qvec",
    "Qvec-",
    "showFilenames-",
    "Y-",
    "arm64EC",
    "vlen",
    "vlen=256",
    "vlen=512",
    "fp:precise",
    "fp:fast",
    "fp:strict",
    "fp:except",
    "fp:except-",
    "w",
    "W0",
    "W1",
    "W2",
    "W3",
    "W4",
    "Wall",
    "WX",
    "WX-",
    "external:W0",
    "external:W1",
    "external:W2",
    "external:W3",
    "external:W4",
    "external:anglebrackets",
];
const WARN_PREFIX: &[&str] = &["wd", "we", "wl", "wo", "w1", "w2", "w3", "w4"];
const MSVC_STD: &[&str] =
    &["c11", "c17", "c23", "clatest", "c++11", "c++14", "c++17", "c++20", "c++23", "c++23preview", "c++2b", "c++latest"];
const PIN_FLAGS: &[(&str, u8)] = &[
    ("winsysroot", PIN_WSR),
    ("vctoolsdir", PIN_VCT),
    ("vctoolsversion", PIN_VCTV),
    ("winsdkdir", PIN_SDK),
    ("winsdkversion", PIN_SDKV),
];
const VAL_FLAGS: &[&str] = &["external:I", "imsvc", "FI", "I", "D"];

fn digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

fn chars_ok(s: &str, extra: &[u8]) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || extra.contains(&b))
}

fn is_c_ident(s: &str) -> bool {
    let mut b = s.bytes();
    b.next().is_some_and(|c| c.is_ascii_alphabetic() || c == b'_') && b.all(|c| c.is_ascii_alphanumeric() || c == b'_')
}

fn valid_o(rest: &str) -> bool {
    let (b, mut i) = (rest.as_bytes(), 0);
    while i < b.len() {
        if b"d12xst".contains(&b[i]) {
            i += 1;
        } else if b[i] == b'b' && matches!(b.get(i + 1), Some(b'0'..=b'2')) {
            i += 2;
        } else if b"iyg".contains(&b[i]) {
            i += 1 + usize::from(b.get(i + 1) == Some(&b'-'));
        } else {
            return false;
        }
    }
    !b.is_empty()
}

fn valid_eh(rest: &str) -> bool {
    let (b, mut i) = (rest.as_bytes(), 0);
    while i < b.len() {
        if b"sacr".contains(&b[i]) {
            i += 1 + usize::from(b.get(i + 1) == Some(&b'-'));
        } else {
            return false;
        }
    }
    !b.is_empty()
}

fn is_allowed_msvc(f: &str) -> bool {
    ALLOWED_EXACT.contains(&f)
        || f.starts_with("Fd")
        || f.strip_prefix('O').is_some_and(valid_o)
        || f.strip_prefix("EH").is_some_and(valid_eh)
        || WARN_PREFIX.iter().any(|p| f.strip_prefix(p).is_some_and(digits))
        || f.strip_prefix("Gs").is_some_and(digits)
        || f.strip_prefix("Zp").is_some_and(|r| ["1", "2", "4", "8", "16"].contains(&r))
        || f.strip_prefix("std:").is_some_and(|r| MSVC_STD.contains(&r))
        || f.strip_prefix("source-charset:").or_else(|| f.strip_prefix("execution-charset:")).is_some_and(|r| chars_ok(r, b"-_."))
        || f.strip_prefix("Zc:").is_some_and(|r| chars_ok(r, b"-_,=+"))
        || f.strip_prefix("arch:").is_some_and(|r| !r.eq_ignore_ascii_case("native") && chars_ok(r, b"-_.+"))
        || f.strip_prefix("tune:")
            .is_some_and(|r| r.split('+').next().is_some_and(|b| !b.eq_ignore_ascii_case("native")) && chars_ok(r, b"-_.+"))
        || f.strip_prefix("diagnostics:").is_some_and(|r| ["caret", "classic", "column"].contains(&r))
}

fn take_val(args: &[String], i: usize, rest: &str) -> Result<usize, Vec<String>> {
    if !rest.is_empty() {
        Ok(1)
    } else if args.get(i + 1).is_some() {
        Ok(2)
    } else {
        Err(vec![format!("flag {} without a value", args[i])])
    }
}

pub(super) fn classify_msvc<'a>(args: &'a [String], i: usize, cwd: &Path) -> Result<MsvcStep<'a>, Vec<String>> {
    use MsvcStep::*;
    let a = &args[i];
    let Some(f) = a.strip_prefix('/').or_else(|| a.strip_prefix('-')) else { return Ok(NotMsvc) };
    if f == "c" {
        return Ok(Compile);
    }
    if f == "showIncludes" || f == "showIncludes:user" {
        return Ok(Show(if f == "showIncludes" { ShowIncludes::All } else { ShowIncludes::User }));
    }
    if let Some(v) = fo_val(f) {
        return match v {
            Some(val) if !resolve_under(cwd, Path::new(val)).is_dir() => Ok(Output(val)),
            _ => Err(vec!["invalid or directory /Fo output".into()]),
        };
    }
    if let Some(rest) = f.strip_prefix("Fi") {
        if rest.strip_prefix(':').unwrap_or(rest).is_empty() {
            return Err(vec![format!("flag {a} without a value")]);
        }
        return Ok(Fi);
    }
    if HAZARD_EXACT.contains(&f) || HAZARD_PREFIX.iter().any(|p| f.starts_with(p)) {
        return Ok(Hazard);
    }
    if let Some((bit, rest)) = PIN_FLAGS.iter().find_map(|&(n, bit)| f.strip_prefix(n).map(|r| (bit, r))) {
        return if rest.starts_with(':') { Ok(Unknown) } else { Ok(Keep(take_val(args, i, rest)?, bit)) };
    }
    if let Some(rest) = VAL_FLAGS
        .iter()
        .find_map(|&n| f.strip_prefix(n))
        .or_else(|| f.strip_prefix('U').filter(|r| r.is_empty() || is_c_ident(r)))
    {
        return Ok(Keep(take_val(args, i, rest)?, 0));
    }
    if is_allowed_msvc(f) { Ok(Allowed(f)) } else { Ok(NotMsvc) }
}

pub(super) fn hazard_msg(flag: &str) -> String {
    format!("denied hazard flag {flag} (cannot be admitted via allow_flags)")
}

#[cfg(test)]
mod tests {
    use super::super::{compute_direct_key, parse_cacheable_compile};
    use super::*;
    use crate::{ActionCache, ActionExecCtx, ActionLookupOutcome};
    use layr_core::Repo;
    use std::fs;
    use std::process::Command;

    fn sv(xs: &[&str]) -> Vec<String> {
        xs.iter().map(|s| s.to_string()).collect()
    }

    fn temp_repo(label: &str) -> (Repo, PathBuf) {
        let root = std::env::temp_dir().join(format!("layr-clang-cl-v2-{label}-{}", rand::random::<u64>()));
        fs::create_dir_all(&root).unwrap();
        let repo = Repo::init(root.join("home"), "demo").unwrap();
        let work = root.join("work");
        fs::create_dir_all(&work).unwrap();
        (repo, work)
    }

    fn find_clang_cl() -> Option<String> {
        for cand in [
            "/opt/homebrew/opt/llvm@22/bin/clang-cl",
            "/opt/homebrew/opt/llvm/bin/clang-cl",
            "/usr/local/opt/llvm/bin/clang-cl",
            r"C:\Program Files\LLVM\bin\clang-cl.exe",
            "clang-cl.exe",
            "clang-cl",
        ] {
            if Command::new(cand).arg("--version").output().is_ok_and(|o| o.status.success()) {
                return Some(cand.to_string());
            }
        }
        None
    }

    fn require_clang_cl(test_name: &str) -> Option<String> {
        if let Some(cc) = find_clang_cl() {
            return Some(cc);
        }
        if crate::env_flag("LAYR_REQUIRE_CLANG_CL") {
            panic!("{test_name}: LAYR_REQUIRE_CLANG_CL=1 is set, but clang-cl was not found");
        }
        eprintln!("skipping {test_name}: clang-cl not found");
        None
    }

    fn pinned_env(work: &Path) -> BTreeMap<String, String> {
        let mut env = ActionExecCtx::from_current_process().env;
        env.insert("VCToolsInstallDir".into(), work.join("vc").to_string_lossy().into_owned());
        env.insert("WindowsSdkDir".into(), work.join("sdk").to_string_lossy().into_owned());
        env.insert("WindowsSDKVersion".into(), "10.0.22621.0".into());
        env
    }

    fn run_cc(cwd: &Path, args: &[String], env: &BTreeMap<String, String>) {
        let mut cmd = Command::new(&args[0]);
        cmd.args(&args[1..]).current_dir(cwd);
        ActionExecCtx::apply_env(&mut cmd, env);
        let out = cmd.output().unwrap();
        assert!(out.status.success(), "compile failed: {args:?}\nstderr: {}", String::from_utf8_lossy(&out.stderr));
    }

    #[test]
    fn driver_detection_handles_windows_paths_and_case() {
        for ok in [
            "clang-cl",
            "clang-cl.exe",
            "CLANG-CL.EXE",
            r"C:\LLVM\bin\clang-cl.exe",
            "/opt/llvm/bin/clang-cl-21",
            "clang-cl-18.exe",
        ] {
            assert!(is_clang_cl_driver(ok), "expected clang-cl: {ok}");
            assert!(super::super::is_supported_cc_binary(ok), "expected supported: {ok}");
        }
        for bad in ["clang", "clang++", "cl.exe", "gcc", "cc", "rustc"] {
            assert!(!is_clang_cl_driver(bad), "unexpected clang-cl: {bad}");
        }
    }

    #[test]
    fn accepts_chromium_flags_enforces_fo_and_rejects_hazards_and_colon_pins() {
        let (repo, work) = temp_repo("flags");
        fs::create_dir_all(work.join("out")).unwrap();
        fs::create_dir_all(work.join("sub")).unwrap();
        fs::write(work.join("a.cc"), "int x = 1;\n").unwrap();
        fs::write(work.join("sub/b.cc"), "int y = 2;\n").unwrap();
        let parse = |args: &[&str]| parse_cacheable_compile(&repo.db, "clang-cl.exe", &sv(args), &work);

        let full = parse(&[
            "/nologo",
            "/c",
            "/FS",
            "/Fdout/test.pdb",
            "/Fd:out/t2.pdb",
            "/Fd",
            "/Zi",
            "/RTC1",
            "/RTCsu",
            "-fmsc-version=1933",
            "-fms-compatibility-version=19.33",
            "-fansi-escape-codes",
            "-gcodeview-ghash",
            "-gno-codeview-command-line",
            "/Foa.obj",
            "/Fi:a.i",
            "/showIncludes",
            "/clang:-MD",
            "/clang:-MF",
            "/clang:a.d",
            "/clang:-MT",
            "/clang:custom.obj",
            "/I",
            "inc",
            "/Iinc2",
            "/imsvc",
            "sys",
            "/external:I",
            "ext",
            "/D",
            "FOO=1",
            "/DBAR=2",
            "/U",
            "OLD",
            "/UOLD2",
            "/FI",
            "forced.h",
            "/winsysroot",
            "wsr",
            "/vctoolsdir",
            "vct",
            "/vctoolsversion",
            "14.40",
            "/winsdkdir",
            "sdk",
            "/winsdkversion",
            "10.0.22621.0",
            "/std:c++20",
            "/O2",
            "/MD",
            "/GR-",
            "/GS-",
            "/Gw",
            "/Gy",
            "/GF",
            "/EHs-c-",
            "/W4",
            "/WX",
            "/wd4244",
            "/TP",
            "/utf-8",
            "/Brepro",
            "/Zc:inline",
            "/arch:AVX2",
            "/diagnostics:caret",
            "--",
            "a.cc",
        ])
        .expect("full chromium flag set must be accepted");
        assert!(full.is_clang_cl);
        assert!(full.key_output_spelling);
        assert!(full.recorded_args.is_none(), "-gno-codeview-command-line suppresses recorded_args");
        assert_eq!(full.show_includes, Some(ShowIncludes::All));
        assert_eq!(full.output_spelling, "a.obj");
        assert_eq!(full.output_file, PathBuf::from("a.obj"));
        assert_eq!(full.dep_file.as_deref(), Some(Path::new("a.d")));
        assert!(full.canonical_args.iter().any(|a| a == "/Fi:a.i"));
        assert!(!full.preprocess_args.iter().any(|a| a == "/Fi:a.i"));
        assert!(direct_pinned(full.msvc_pins, &BTreeMap::new()));

        // P1-2: /Fo output naming matches clang-cl.
        let nob = parse(&["/c", "/Fob", "a.cc"]).unwrap();
        assert_eq!((nob.output_spelling.as_str(), nob.output_file.as_path()), ("b", Path::new("b.obj")));
        assert_eq!(parse(&["/c", "/Fo:c", "a.cc"]).unwrap().output_file, PathBuf::from("c.obj"));
        assert_eq!(parse(&["/c", "/Foout/d", "a.cc"]).unwrap().output_file, PathBuf::from("out/d.obj"));
        assert_eq!(parse(&["/c", "/Foout/f.", "a.cc"]).unwrap().output_file, PathBuf::from("out/f."));
        assert_eq!(parse(&["/c", "/Fo.foo", "a.cc"]).unwrap().output_file, PathBuf::from(".foo"));
        // P3-3: backslash is a path separator only on Windows.
        let want_bs = if cfg!(windows) { PathBuf::from(r"o.d\q.obj") } else { PathBuf::from(r"o.d\q") };
        assert_eq!(resolve_fo_output(r"o.d\q"), want_bs);
        assert_eq!(parse(&["/c", r"/Foo.d\q", "a.cc"]).unwrap().output_file, want_bs);

        // P3-2: /clang: debug/codeview flags override native flags.
        let cv_pt =
            parse(&["/c", "/Z7", "/clang:-gcodeview-command-line", "-gno-codeview-command-line", "/Foa.obj", "a.cc"]).unwrap();
        assert!(cv_pt.recorded_args.is_some(), "/clang:-gcodeview-command-line must override native -gno-codeview-command-line");
        let g0_pt = parse(&["/c", "/clang:-g0", "/Z7", "/Foa.obj", "a.cc"]).unwrap();
        assert!(!g0_pt.key_output_spelling && g0_pt.recorded_args.is_none(), "/clang:-g0 must override native /Z7");

        // P2-R2-1: absolute compilation-dir with debug info keys absolute output path.
        for flag in ["-fdebug-compilation-dir=/proj", "-ffile-compilation-dir=/proj", r"-fdebug-compilation-dir=C:\proj"] {
            let p_abs = parse(&["/c", "/Z7", "-gno-codeview-command-line", flag, "/Fox.obj", "a.cc"]).unwrap();
            assert!(p_abs.key_abs_output_path, "expected key_abs_output_path for {flag}");
        }
        let p_rel = parse(&["/c", "/Z7", "-gno-codeview-command-line", "-fdebug-compilation-dir=.", "/Fox.obj", "a.cc"]).unwrap();
        assert!(!p_rel.key_abs_output_path, "relative compilation dir must stay checkout-portable");

        // P2-R3-1: clang-cl ignores -Wa compilation dirs; /clang: overrides native including empty =.
        for wa in ["-Wa,-fdebug-compilation-dir,.", "/clang:-Wa,-fdebug-compilation-dir,."] {
            let p_wa = parse(&["/c", "/Z7", "-gno-codeview-command-line", wa, "/Fox.obj", "a.cc"]).unwrap();
            assert!(!p_wa.explicit_compilation_dir, "{wa} must not set explicit_compilation_dir");
            let p_abs_wa =
                parse(&["/c", "/Z7", "-gno-codeview-command-line", "-fdebug-compilation-dir=/proj", wa, "/Fox.obj", "a.cc"])
                    .unwrap();
            assert!(p_abs_wa.explicit_compilation_dir && p_abs_wa.key_abs_output_path, "{wa} must not override abs dir");
        }
        let p_empty_pt = parse(&[
            "/c",
            "/Z7",
            "-gno-codeview-command-line",
            "/clang:-fdebug-compilation-dir=",
            "-fdebug-compilation-dir=.",
            "/Fox.obj",
            "a.cc",
        ])
        .unwrap();
        assert!(!p_empty_pt.explicit_compilation_dir, "/clang:-fdebug-compilation-dir= must clear native comp dir");

        // P2-R3-2: recorded cmdline stays checkout-portable only for effective relative -ffile-compilation-dir.
        let p_dbg_rec = parse(&["/c", "/Z7", "-fdebug-compilation-dir=.", "/Fox.obj", "a.cc"]).unwrap();
        assert!(p_dbg_rec.recorded_args.is_some() && !p_dbg_rec.effective_relative_file_cd);
        let p_file_rec = parse(&["/c", "/Z7", "-ffile-compilation-dir=.", "/Fox.obj", "a.cc"]).unwrap();
        assert!(p_file_rec.recorded_args.is_some() && p_file_rec.effective_relative_file_cd);
        let p_file_empty =
            parse(&["/c", "/Z7", "-ffile-compilation-dir=.", "-ffile-compilation-dir=", "/Fox.obj", "a.cc"]).unwrap();
        assert!(!p_file_empty.explicit_compilation_dir && !p_file_empty.effective_relative_file_cd);

        // P3-R3-1: any -gcodeview remains path-bearing even when paired with /clang:-g0 in either order.
        for flags in [
            ["-gcodeview", "/clang:-g0"],
            ["/clang:-g0", "-gcodeview"],
            ["/clang:-gcodeview", "/clang:-g0"],
            ["/clang:-g0", "/clang:-gcodeview"],
        ] {
            let p_gv = parse(&["/c", flags[0], flags[1], "/Foaaaa.obj", "a.cc"]).unwrap();
            assert!(p_gv.key_output_spelling, "expected key_output_spelling for {flags:?}");
        }

        // P3-8: CLANG_CL_ONLY_ENV_VARS slice matches the 12 MSVC env vars.
        assert_eq!(super::super::CLANG_CL_ONLY_ENV_VARS.len(), 12);
        assert_eq!(super::super::CLANG_CL_ONLY_ENV_VARS[0], "INCLUDE");
        assert_eq!(super::super::CLANG_CL_ONLY_ENV_VARS[11], "UCRTVersion");

        // P2-1: default depfile path is ./<input-stem>.d, NOT out/<obj-stem>.d.
        let def_dep = parse(&["/c", "/clang:-MD", "/Foout/renamed.obj", "sub/b.cc"]).unwrap();
        assert_eq!(def_dep.dep_file.as_deref(), Some(Path::new("b.d")));

        // P1-4: /Z7 sets key_output_spelling and recorded_args unless -gno-codeview-command-line.
        let z7 = parse(&["/c", "/Z7", "/Foa.obj", "a.cc"]).unwrap();
        assert!(z7.key_output_spelling && z7.recorded_args.is_some());
        let z7_g0 = parse(&["/c", "/Z7", "-g0", "/Foa.obj", "a.cc"]).unwrap();
        assert!(z7_g0.key_output_spelling, "bare -g0 does not disable /Z7");
        let z7_cg0 = parse(&["/c", "/Z7", "/clang:-g0", "/Foa.obj", "a.cc"]).unwrap();
        assert!(!z7_cg0.key_output_spelling && z7_cg0.recorded_args.is_none());

        // P1-3: direct_pinned fails closed unless toolset + SDK are pinned.
        let plain = parse(&["/c", "/Foa.obj", "a.cc"]).unwrap();
        assert!(!direct_pinned(plain.msvc_pins, &BTreeMap::new()));
        let wsr_only = parse(&["/c", "/winsysroot", "wsr", "/Foa.obj", "a.cc"]).unwrap();
        assert!(!direct_pinned(wsr_only.msvc_pins, &BTreeMap::new()));
        let sdk_only = parse(&["/c", "/winsdkdir", "sdk", "/Foa.obj", "a.cc"]).unwrap();
        assert!(!direct_pinned(sdk_only.msvc_pins, &BTreeMap::new()));
        let vc_only = parse(&["/c", "/vctoolsdir", "vc", "/Foa.obj", "a.cc"]).unwrap();
        assert!(!direct_pinned(vc_only.msvc_pins, &BTreeMap::new()));
        assert!(direct_pinned(plain.msvc_pins, &pinned_env(&work)));
        let vc_only_env = BTreeMap::from([
            ("VCINSTALLDIR".into(), work.join("vc").to_string_lossy().into_owned()),
            ("WindowsSdkDir".into(), work.join("sdk").to_string_lossy().into_owned()),
            ("WindowsSDKVersion".into(), "10.0.22621.0".into()),
        ]);
        assert!(!direct_pinned(plain.msvc_pins, &vc_only_env));
        let mut vc_ver_env = vc_only_env.clone();
        vc_ver_env.insert("VCToolsVersion".into(), "14.40.33807".into());
        assert!(direct_pinned(plain.msvc_pins, &vc_ver_env));
        let vc_vctv_flag = parse(&["/c", "/vctoolsversion", "14.40", "/Foa.obj", "a.cc"]).unwrap();
        assert!(direct_pinned(vc_vctv_flag.msvc_pins, &vc_only_env));

        // Joined pin flags work (no colon form).
        assert!(parse(&["/c", "/winsysrootwsr", "/vctoolsversion14.40", "/winsdkversion10.0", "/Foa.obj", "a.cc"]).is_ok());

        let bad_cases: &[&[&str]] = &[
            &["/c", "/Fo", "a.obj", "a.cc"],
            &["/c", "/Fo:", "a.cc"],
            &["/c", "/Foout/", "a.cc"],
            &["/c", "/Foout\\", "a.cc"],
            &["/c", "/Foout", "a.cc"],
            &["/c", "/Fd", "bar.pdb", "/Foa.obj", "a.cc"],
            &["/c", "--", "a.cc", "/Foa.obj"],
            &["/c", "/Foa.obj", "/winsysroot:wsr", "a.cc"],
            &["/c", "/Foa.obj", "/vctoolsdir:vc", "a.cc"],
            &["/c", "/Foa.obj", "/winsdkdir:sdk", "a.cc"],
            &["/c", "/Foa.obj", "/vctoolsversion:14.40", "a.cc"],
            &["/c", "/Foa.obj", "/winsdkversion:10.0", "a.cc"],
            &["/c", "/ZI", "/Foa.obj", "a.cc"],
            &["/c", "/Zd", "/Foa.obj", "a.cc"],
            &["/c", "/Yc", "/Foa.obj", "a.cc"],
            &["/c", "/Yustdafx.h", "/Foa.obj", "a.cc"],
            &["/c", "/Fpfoo.pch", "/Foa.obj", "a.cc"],
            &["/c", "/link", "/Foa.obj", "a.cc"],
            &["/c", "/Fea.exe", "/Foa.obj", "a.cc"],
            &["/c", "/Faa.asm", "/Foa.obj", "a.cc"],
            &["/c", "/Fma.map", "/Foa.obj", "a.cc"],
            &["/c", "/GL", "/Foa.obj", "a.cc"],
            &["/c", "/Foa.obj", "/showIncludes:user", "/clang:-MD", "/clang:-MF", "/clang:a.d", "a.cc"],
            &["/c", "/Foa.obj", "-MMD", "-MF", "a.d", "a.cc"],
            &["/c", "/Foa.obj", "/clang:-MF", "a.d", "a.cc"],
            &["/c", "/Foa.obj", "/clang:-o", "/clang:b.obj", "a.cc"],
            &["/c", "/Foa.obj", "/external:env:MY_INC", "a.cc"],
            &["/c", "/Foa.obj", "/arch:native", "a.cc"],
            &["/c", "/Foa.obj", "-F", "fw", "a.cc"],
            &["/c", "/Foa.obj", "-iframework", "fw", "a.cc"],
            &["/c", "/Foa.obj", "-isysroot", "sdk", "a.cc"],
        ];
        for args in bad_cases {
            assert!(parse(args).is_err(), "expected rejection for {args:?}");
        }

        fs::write(work.join("layr.toml"), "[action_cache]\nallow_flags = [\"-ZI\", \"-Zd\", \"-GL\", \"-Fea.exe\"]\n").unwrap();
        for hazard in ["-ZI", "-Zd", "-GL", "-Fea.exe"] {
            let err = parse(&["/c", hazard, "/Foa.obj", "a.cc"]).unwrap_err().join(";");
            assert!(err.contains("denied hazard"), "unexpected error for {hazard}: {err}");
        }

        let _ = fs::remove_dir_all(work.parent().unwrap());
    }

    #[test]
    fn windows_env_vars_key_clang_cl_without_polluting_posix_keys() {
        let (repo, work) = temp_repo("keys");
        fs::write(work.join("a.cc"), "int x = 1;\n").unwrap();
        let src_hash = blake3::hash(b"int x = 1;\n");
        let base_ctx =
            ActionExecCtx { cwd: work.clone(), env: BTreeMap::new(), disable_direct: false, action_cache_max_bytes: None };

        let md = parse_cacheable_compile(&repo.db, "clang-cl", &sv(&["/c", "/MD", "/Foa.obj", "a.cc"]), &work).unwrap();
        let mt = parse_cacheable_compile(&repo.db, "clang-cl", &sv(&["/c", "/MT", "/Foa.obj", "a.cc"]), &work).unwrap();
        let k_md = compute_direct_key("clang-cl\0v1", &md, &src_hash, &base_ctx);
        assert_ne!(k_md, compute_direct_key("clang-cl\0v1", &mt, &src_hash, &base_ctx));

        for (var, val) in [("INCLUDE", r"C:\inc"), ("LIB", r"C:\lib"), ("VCINSTALLDIR", r"C:\vc"), ("CL", "/DFOO")] {
            let mut ctx = base_ctx.clone();
            ctx.env.insert(var.into(), val.into());
            assert_ne!(k_md, compute_direct_key("clang-cl\0v1", &md, &src_hash, &ctx), "{var} must key clang-cl");
        }

        let posix = parse_cacheable_compile(&repo.db, "clang", &sv(&["-c", "-o", "a.o", "a.cc"]), &work).unwrap();
        let k_posix = compute_direct_key("clang\0v1", &posix, &src_hash, &base_ctx);
        let mut dirty_ctx = base_ctx.clone();
        for (var, val) in [("INCLUDE", r"C:\inc"), ("LIB", r"C:\lib"), ("CL", "/DFOO"), ("VCINSTALLDIR", r"C:\vc")] {
            dirty_ctx.env.insert(var.into(), val.into());
        }
        assert_eq!(k_posix, compute_direct_key("clang\0v1", &posix, &src_hash, &dirty_ctx));

        for var in ["CL", "_CL_"] {
            let mut ctx = base_ctx.clone();
            ctx.env.insert(var.into(), "/DFOO=1".into());
            let out = ActionCache::lookup_in_ctx(&repo.pool, &repo.db, &sv(&["clang-cl", "/c", "/Foa.obj", "a.cc"]), &ctx, None)
                .unwrap();
            assert!(matches!(out, ActionLookupOutcome::Passthrough { ref reason } if reason.contains("CL")));
        }

        let _ = fs::remove_dir_all(work.parent().unwrap());
    }

    #[test]
    fn real_clang_cl_e2e_fo_debug_depfile_toolset_shadows_and_builtins() {
        let Some(cc) = require_clang_cl("real_clang_cl_e2e_fo_debug_depfile_toolset_shadows_and_builtins") else {
            return;
        };
        let (repo, work) = temp_repo("live");
        for d in ["inc1", "inc2", "sub", "sys", "out", "bin1", "bin2", "binc"] {
            fs::create_dir_all(work.join(d)).unwrap();
        }
        fs::write(work.join("inc2/hdr.h"), "#define VAL 10\n").unwrap();
        fs::write(work.join("sub/includer.h"), "#include \"hdr.h\"\n").unwrap();
        fs::write(work.join("sys/sysh.h"), "#define SYS_VAL 5\n").unwrap();
        fs::write(work.join("forced.h"), "#define FORCED 2\n").unwrap();
        fs::write(
            work.join("main.cc"),
            "#include \"sub/includer.h\"\n#include <sysh.h>\nint f() { return VAL + SYS_VAL + FORCED; }\n",
        )
        .unwrap();
        let orig_path = std::env::var("PATH").unwrap_or_default();
        let env = pinned_env(&work);
        let ctx = ActionExecCtx { cwd: work.clone(), env: env.clone(), ..ActionExecCtx::from_current_process() };

        // 1. Bare /Fo rejected.
        let bare = sv(&[&cc, "/nologo", "/c", "/Fo", "bare.obj", "main.cc"]);
        assert!(matches!(
            ActionCache::lookup_in_ctx(&repo.pool, &repo.db, &bare, &ctx, None).unwrap(),
            ActionLookupOutcome::Passthrough { .. }
        ));

        // 2. P1-2 & P2-1: /Foc -> c.obj, /clang:-MD /Foout/a.obj -> ./main.d.
        let no_ext = sv(&[&cc, "/nologo", "/c", "/Brepro", "/Iinc2", "/imsvc", "sys", "/FIforced.h", "/Foc", "main.cc"]);
        let ActionLookupOutcome::Miss(m_ne) = ActionCache::lookup_in_ctx(&repo.pool, &repo.db, &no_ext, &ctx, None).unwrap()
        else {
            panic!("expected miss for /Foc");
        };
        run_cc(&work, &no_ext, &env);
        assert!(work.join("c.obj").is_file());
        assert!(ActionCache::store_prepared(&repo.pool, &repo.db, &m_ne).unwrap().is_some());
        fs::remove_file(work.join("c.obj")).unwrap();
        assert!(matches!(
            ActionCache::lookup_in_ctx(&repo.pool, &repo.db, &no_ext, &ctx, None).unwrap(),
            ActionLookupOutcome::Hit { .. }
        ));
        assert!(work.join("c.obj").is_file());

        let dep_args = sv(&[
            &cc,
            "/nologo",
            "/c",
            "/Brepro",
            "/DDEP_TEST=1",
            "/Iinc2",
            "/imsvc",
            "sys",
            "/FIforced.h",
            "/clang:-MD",
            "/Foout/a.obj",
            "main.cc",
        ]);
        let ActionLookupOutcome::Miss(m_dep) = ActionCache::lookup_in_ctx(&repo.pool, &repo.db, &dep_args, &ctx, None).unwrap()
        else {
            panic!("expected miss for default depfile");
        };
        run_cc(&work, &dep_args, &env);
        assert!(work.join("main.d").is_file() && !work.join("out/a.d").exists());
        assert!(ActionCache::store_prepared(&repo.pool, &repo.db, &m_dep).unwrap().is_some());
        fs::remove_file(work.join("out/a.obj")).unwrap();
        fs::remove_file(work.join("main.d")).unwrap();
        assert!(matches!(
            ActionCache::lookup_in_ctx(&repo.pool, &repo.db, &dep_args, &ctx, None).unwrap(),
            ActionLookupOutcome::Hit { .. }
        ));
        let restored_d = fs::read_to_string(work.join("main.d")).unwrap();
        assert!(restored_d.starts_with("out/a.obj:"), "unexpected depfile target: {restored_d}");
        assert!(!work.join("out/a.d").exists());

        // 3. P1-6 & P2-6: includer-relative shadow invalidates direct hit.
        let args = sv(&[
            &cc,
            "/nologo",
            "/c",
            "/Brepro",
            "/showIncludes:user",
            "/Iinc1",
            "/Iinc2",
            "/imsvc",
            "sys",
            "/FIforced.h",
            "/clang:-MMD",
            "/clang:-MF",
            "/clang:u.d",
            "/Fo:out/u.obj",
            "main.cc",
        ]);
        ActionCache::zero_stats(&repo.db).unwrap();
        let ActionLookupOutcome::Miss(m_u) = ActionCache::lookup_in_ctx(&repo.pool, &repo.db, &args, &ctx, None).unwrap() else {
            panic!("expected miss for showIncludes:user");
        };
        run_cc(&work, &args, &env);
        assert!(ActionCache::store_prepared(&repo.pool, &repo.db, &m_u).unwrap().is_some());
        fs::remove_file(work.join("out/u.obj")).unwrap();
        fs::remove_file(work.join("u.d")).unwrap();
        let ActionLookupOutcome::Hit { show_includes, .. } =
            ActionCache::lookup_in_ctx(&repo.pool, &repo.db, &args, &ctx, None).unwrap()
        else {
            panic!("expected direct hit");
        };
        let si = show_includes.unwrap();
        assert!(si.contains("hdr.h") && si.contains("forced.h") && !si.contains("sysh.h"), "bad showIncludes: {si:?}");
        let stats_u = ActionCache::stats(&repo.db).unwrap();
        assert_eq!((stats_u.hits, stats_u.direct_hits), (1, u64::from(cfg!(unix))));

        fs::write(work.join("sub/hdr.h"), "#define VAL 99\n").unwrap();
        assert!(matches!(
            ActionCache::lookup_in_ctx(&repo.pool, &repo.db, &args, &ctx, None).unwrap(),
            ActionLookupOutcome::Miss(_)
        ));
        fs::remove_file(work.join("sub/hdr.h")).unwrap();

        // 4. P1-4: /Z7 keys output spelling and command-line args unless -gno-codeview-command-line.
        let z7_a =
            sv(&[&cc, "/nologo", "/c", "/Brepro", "/Z7", "/Iinc2", "/imsvc", "sys", "/FIforced.h", "/Foout/z1.obj", "main.cc"]);
        let z7_b =
            sv(&[&cc, "/nologo", "/c", "/Brepro", "/Z7", "/Iinc2", "/imsvc", "sys", "/FIforced.h", "/Foout/z2.obj", "main.cc"]);
        let ActionLookupOutcome::Miss(mz1) = ActionCache::lookup_in_ctx(&repo.pool, &repo.db, &z7_a, &ctx, None).unwrap() else {
            panic!("expected miss z7_a");
        };
        run_cc(&work, &z7_a, &env);
        assert!(ActionCache::store_prepared(&repo.pool, &repo.db, &mz1).unwrap().is_some());
        assert!(matches!(
            ActionCache::lookup_in_ctx(&repo.pool, &repo.db, &z7_b, &ctx, None).unwrap(),
            ActionLookupOutcome::Miss(_)
        ));
        let z7_gno_1 = sv(&[
            &cc,
            "/nologo",
            "/c",
            "/Brepro",
            "/Z7",
            "-gno-codeview-command-line",
            "/Iinc2",
            "/imsvc",
            "sys",
            "/FIforced.h",
            "/clang:-MD",
            "/clang:-MF",
            "/clang:out/g1.d",
            "/Foout/gn.obj",
            "main.cc",
        ]);
        let z7_gno_2 = sv(&[
            &cc,
            "/nologo",
            "/c",
            "/Brepro",
            "/Z7",
            "-gno-codeview-command-line",
            "/Iinc2",
            "/imsvc",
            "sys",
            "/FIforced.h",
            "/clang:-MD",
            "/clang:-MF",
            "/clang:out/g2.d",
            "/Foout/gn.obj",
            "main.cc",
        ]);
        let ActionLookupOutcome::Miss(mg1) = ActionCache::lookup_in_ctx(&repo.pool, &repo.db, &z7_gno_1, &ctx, None).unwrap()
        else {
            panic!("expected miss z7_gno_1");
        };
        run_cc(&work, &z7_gno_1, &env);
        assert!(ActionCache::store_prepared(&repo.pool, &repo.db, &mg1).unwrap().is_some());
        fs::remove_file(work.join("out/gn.obj")).unwrap();
        assert!(matches!(
            ActionCache::lookup_in_ctx(&repo.pool, &repo.db, &z7_gno_2, &ctx, None).unwrap(),
            ActionLookupOutcome::Hit { .. }
        ));

        // 5. P1-3: unpinned disables Direct Mode; switching cl.exe on PATH misses when pinned without -fmsc-version.
        let unpinned_ctx = ActionExecCtx {
            cwd: work.clone(),
            env: BTreeMap::from([("PATH".into(), orig_path.clone())]),
            ..ActionExecCtx::from_current_process()
        };
        ActionCache::zero_stats(&repo.db).unwrap();
        let unp_args =
            sv(&[&cc, "/nologo", "/c", "/Brepro", "/Iinc2", "/imsvc", "sys", "/FIforced.h", "/Foout/unp.obj", "main.cc"]);
        let ActionLookupOutcome::Miss(m_unp) =
            ActionCache::lookup_in_ctx(&repo.pool, &repo.db, &unp_args, &unpinned_ctx, None).unwrap()
        else {
            panic!("expected miss unpinned");
        };
        run_cc(&work, &unp_args, &unpinned_ctx.env);
        assert!(ActionCache::store_prepared(&repo.pool, &repo.db, &m_unp).unwrap().is_some());
        fs::remove_file(work.join("out/unp.obj")).unwrap();
        assert!(matches!(
            ActionCache::lookup_in_ctx(&repo.pool, &repo.db, &unp_args, &unpinned_ctx, None).unwrap(),
            ActionLookupOutcome::Hit { .. }
        ));
        assert_eq!(ActionCache::stats(&repo.db).unwrap().direct_hits, 0);

        for (dir, body) in [("bin1", "#!/bin/sh\necho 19.33\n"), ("bin2", "#!/bin/sh\necho 19.40\n")] {
            let p = work.join(dir).join("cl.exe");
            fs::write(&p, body).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
            }
        }
        let sep = if cfg!(windows) { ';' } else { ':' };
        let mut ctx_cl1 = ctx.clone();
        ctx_cl1.env.insert("PATH".into(), format!("{}{sep}{orig_path}", work.join("bin1").display()));
        let mut ctx_cl2 = ctx.clone();
        ctx_cl2.env.insert("PATH".into(), format!("{}{sep}{orig_path}", work.join("bin2").display()));
        let cl_args =
            sv(&[&cc, "/nologo", "/c", "/Brepro", "/Iinc2", "/imsvc", "sys", "/FIforced.h", "/Foout/cl.obj", "main.cc"]);
        let ActionLookupOutcome::Miss(m_cl) = ActionCache::lookup_in_ctx(&repo.pool, &repo.db, &cl_args, &ctx_cl1, None).unwrap()
        else {
            panic!("expected miss cl1");
        };
        run_cc(&work, &cl_args, &ctx_cl1.env);
        assert!(ActionCache::store_prepared(&repo.pool, &repo.db, &m_cl).unwrap().is_some());
        assert!(matches!(
            ActionCache::lookup_in_ctx(&repo.pool, &repo.db, &cl_args, &ctx_cl2, None).unwrap(),
            ActionLookupOutcome::Miss(_)
        ));

        // 6. P2-6: builtin-header collisions (stddef.h, limits.h, mmintrin.h).
        fs::write(work.join("bi.cc"), "#include <stddef.h>\n#include <limits.h>\nint b() { return 0; }\n").unwrap();
        let bi_args = sv(&[&cc, "/nologo", "/c", "/Brepro", "/Ibinc", "/Foout/bi.obj", "bi.cc"]);
        let ActionLookupOutcome::Miss(m_bi) = ActionCache::lookup_in_ctx(&repo.pool, &repo.db, &bi_args, &ctx, None).unwrap()
        else {
            panic!("expected miss builtin stddef");
        };
        run_cc(&work, &bi_args, &env);
        assert!(ActionCache::store_prepared(&repo.pool, &repo.db, &m_bi).unwrap().is_some());
        fs::write(work.join("binc/stddef.h"), "/* shadow */\n").unwrap();
        assert!(matches!(
            ActionCache::lookup_in_ctx(&repo.pool, &repo.db, &bi_args, &ctx, None).unwrap(),
            ActionLookupOutcome::Miss(_)
        ));
        fs::remove_file(work.join("binc/stddef.h")).unwrap();

        fs::write(work.join("mm.cc"), "#include <mmintrin.h>\nint m() { return 0; }\n").unwrap();
        let mm_args =
            sv(&[&cc, "/nologo", "/c", "--target=x86_64-pc-windows-msvc", "/Brepro", "/Ibinc", "/Foout/mm.obj", "mm.cc"]);
        let ActionLookupOutcome::Miss(m_mm) = ActionCache::lookup_in_ctx(&repo.pool, &repo.db, &mm_args, &ctx, None).unwrap()
        else {
            panic!("expected miss mmintrin");
        };
        run_cc(&work, &mm_args, &env);
        assert!(ActionCache::store_prepared(&repo.pool, &repo.db, &m_mm).unwrap().is_some());
        fs::write(work.join("binc/mmintrin.h"), "/* shadow */\n").unwrap();
        assert!(matches!(
            ActionCache::lookup_in_ctx(&repo.pool, &repo.db, &mm_args, &ctx, None).unwrap(),
            ActionLookupOutcome::Miss(_)
        ));

        // 7. P2-7: common Chromium/CMake flags hit Direct Mode end-to-end.
        let cr_args = sv(&[
            &cc,
            "/nologo",
            "/c",
            "/FS",
            "/Fdout/t.pdb",
            "/Zi",
            "/RTC1",
            "-fmsc-version=1933",
            "-fansi-escape-codes",
            "-gcodeview-ghash",
            "-gno-codeview-command-line",
            "/Iinc2",
            "/imsvc",
            "sys",
            "/FIforced.h",
            "/Foout/cr.obj",
            "--",
            "main.cc",
        ]);
        ActionCache::zero_stats(&repo.db).unwrap();
        let ActionLookupOutcome::Miss(m_cr) = ActionCache::lookup_in_ctx(&repo.pool, &repo.db, &cr_args, &ctx, None).unwrap()
        else {
            panic!("expected miss cr_args");
        };
        run_cc(&work, &cr_args, &env);
        assert!(ActionCache::store_prepared(&repo.pool, &repo.db, &m_cr).unwrap().is_some());
        fs::remove_file(work.join("out/cr.obj")).unwrap();
        assert!(matches!(
            ActionCache::lookup_in_ctx(&repo.pool, &repo.db, &cr_args, &ctx, None).unwrap(),
            ActionLookupOutcome::Hit { .. }
        ));
        let stats_cr = ActionCache::stats(&repo.db).unwrap();
        assert_eq!((stats_cr.hits, stats_cr.direct_hits), (1, u64::from(cfg!(unix))));

        // 8. /w + __DATE__ still fails closed as passthrough.
        fs::write(work.join("dt.cc"), "const char *d = __DATE__;\n").unwrap();
        let dt_args = sv(&[&cc, "/nologo", "/c", "/w", "/Foout/dt.obj", "dt.cc"]);
        assert!(matches!(
            ActionCache::lookup_in_ctx(&repo.pool, &repo.db, &dt_args, &ctx, None).unwrap(),
            ActionLookupOutcome::Passthrough { .. }
        ));

        let _ = fs::remove_dir_all(work.parent().unwrap());
    }

    #[test]
    fn real_clang_cl_abs_comp_dir_and_clang_passthrough_codeview_precedence() {
        let Some(cc) = require_clang_cl("real_clang_cl_abs_comp_dir_and_clang_passthrough_codeview_precedence") else {
            return;
        };
        let (repo, work) = temp_repo("abs-cd-cv");
        let (co1, co2) = (work.join("co1"), work.join("co2"));
        fs::create_dir_all(&co1).unwrap();
        fs::create_dir_all(&co2).unwrap();
        fs::write(co1.join("x.cc"), "int f() { return 42; }\n").unwrap();
        fs::write(co2.join("x.cc"), "int f() { return 42; }\n").unwrap();
        let env = pinned_env(&work);
        let ctx1 = ActionExecCtx { cwd: co1.clone(), env: env.clone(), ..ActionExecCtx::from_current_process() };
        let ctx2 = ActionExecCtx { cwd: co2.clone(), env: env.clone(), ..ActionExecCtx::from_current_process() };

        // P2-R2-1: absolute compilation-dir with /Z7 embeds real cwd in -object-file-name.
        let abs_proj = if cfg!(windows) { r"C:\proj" } else { "/proj" };
        for flag in [format!("-fdebug-compilation-dir={abs_proj}"), format!("-ffile-compilation-dir={abs_proj}")] {
            let args = sv(&[&cc, "/nologo", "/c", "/Brepro", "/Z7", "-gno-codeview-command-line", &flag, "/Fox.obj", "x.cc"]);
            let ActionLookupOutcome::Miss(m1) = ActionCache::lookup_in_ctx(&repo.pool, &repo.db, &args, &ctx1, None).unwrap()
            else {
                panic!("expected miss in co1 for {flag}");
            };
            run_cc(&co1, &args, &env);
            assert!(ActionCache::store_prepared(&repo.pool, &repo.db, &m1).unwrap().is_some());
            assert!(
                matches!(
                    ActionCache::lookup_in_ctx(&repo.pool, &repo.db, &args, &ctx2, None).unwrap(),
                    ActionLookupOutcome::Miss(_)
                ),
                "co2 must miss for {flag} so co1/x.obj is never served"
            );
            run_cc(&co2, &args, &env);
            let obj2 = fs::read(co2.join("x.obj")).unwrap();
            assert!(!obj2.windows(3).any(|w| w == b"co1"), "co2/x.obj must not contain co1 for {flag}");
            assert!(obj2.windows(3).any(|w| w == b"co2"), "co2/x.obj should contain co2 for {flag}");
            let _ = fs::remove_file(co1.join("x.obj"));
            let _ = fs::remove_file(co2.join("x.obj"));
        }

        // Relative compilation-dir stays checkout-portable across co1 -> co2.
        let rel_args = sv(&[
            &cc,
            "/nologo",
            "/c",
            "/Brepro",
            "/Z7",
            "-gno-codeview-command-line",
            "-fdebug-compilation-dir=.",
            "/Fox.obj",
            "x.cc",
        ]);
        let ActionLookupOutcome::Miss(mr) = ActionCache::lookup_in_ctx(&repo.pool, &repo.db, &rel_args, &ctx1, None).unwrap()
        else {
            panic!("expected miss in co1 for relative comp dir");
        };
        run_cc(&co1, &rel_args, &env);
        assert!(ActionCache::store_prepared(&repo.pool, &repo.db, &mr).unwrap().is_some());
        assert!(matches!(
            ActionCache::lookup_in_ctx(&repo.pool, &repo.db, &rel_args, &ctx2, None).unwrap(),
            ActionLookupOutcome::Hit { .. }
        ));

        // P3-2: /clang:-gcodeview-command-line overrides native -gno-codeview-command-line.
        let cv1 = sv(&[
            &cc,
            "/nologo",
            "/c",
            "/Brepro",
            "/Z7",
            "/clang:-gcodeview-command-line",
            "-gno-codeview-command-line",
            "/clang:-MD",
            "/clang:-MF",
            "/clang:cv1.d",
            "/Fox.obj",
            "x.cc",
        ]);
        let cv2 = sv(&[
            &cc,
            "/nologo",
            "/c",
            "/Brepro",
            "/Z7",
            "/clang:-gcodeview-command-line",
            "-gno-codeview-command-line",
            "/clang:-MD",
            "/clang:-MF",
            "/clang:cv2.d",
            "/Fox.obj",
            "x.cc",
        ]);
        let ActionLookupOutcome::Miss(mc) = ActionCache::lookup_in_ctx(&repo.pool, &repo.db, &cv1, &ctx1, None).unwrap() else {
            panic!("expected miss cv1");
        };
        run_cc(&co1, &cv1, &env);
        assert!(ActionCache::store_prepared(&repo.pool, &repo.db, &mc).unwrap().is_some());
        assert!(
            matches!(ActionCache::lookup_in_ctx(&repo.pool, &repo.db, &cv2, &ctx1, None).unwrap(), ActionLookupOutcome::Miss(_)),
            "differing /clang:-MF must miss when /clang:-gcodeview-command-line overrides native -gno-codeview-command-line"
        );

        let _ = fs::remove_dir_all(work.parent().unwrap());
    }

    #[test]
    fn real_clang_cl_wa_and_empty_passthrough_comp_dir_never_leak_co1() {
        let Some(cc) = require_clang_cl("real_clang_cl_wa_and_empty_passthrough_comp_dir_never_leak_co1") else {
            return;
        };
        let (repo, work) = temp_repo("wa-empty-cd");
        let (co1, co2) = (work.join("co1"), work.join("co2"));
        fs::create_dir_all(&co1).unwrap();
        fs::create_dir_all(&co2).unwrap();
        fs::write(co1.join("x.cc"), "int f() { return 42; }\n").unwrap();
        fs::write(co2.join("x.cc"), "int f() { return 42; }\n").unwrap();
        let env = pinned_env(&work);
        let ctx1 = ActionExecCtx { cwd: co1.clone(), env: env.clone(), ..ActionExecCtx::from_current_process() };
        let ctx2 = ActionExecCtx { cwd: co2.clone(), env: env.clone(), ..ActionExecCtx::from_current_process() };
        let abs_flag = format!("-fdebug-compilation-dir={}", if cfg!(windows) { r"C:\proj" } else { "/proj" });
        let cases: &[&[&str]] = &[
            &[&abs_flag, "-Wa,-fdebug-compilation-dir,."],
            &[&abs_flag, "/clang:-Wa,-fdebug-compilation-dir,."],
            &["-Wa,-fdebug-compilation-dir,."],
            &["/clang:-fdebug-compilation-dir=", "-fdebug-compilation-dir=."],
        ];
        for extra in cases {
            let mut args = sv(&[&cc, "/nologo", "/c", "/Brepro", "/Z7", "-gno-codeview-command-line"]);
            args.extend(sv(extra));
            args.extend(sv(&["/Fox.obj", "x.cc"]));
            let ActionLookupOutcome::Miss(m1) = ActionCache::lookup_in_ctx(&repo.pool, &repo.db, &args, &ctx1, None).unwrap()
            else {
                panic!("expected miss in co1 for {extra:?}");
            };
            run_cc(&co1, &args, &env);
            assert!(ActionCache::store_prepared(&repo.pool, &repo.db, &m1).unwrap().is_some());
            assert!(
                matches!(
                    ActionCache::lookup_in_ctx(&repo.pool, &repo.db, &args, &ctx2, None).unwrap(),
                    ActionLookupOutcome::Miss(_)
                ),
                "co2 must miss for {extra:?}"
            );
            run_cc(&co2, &args, &env);
            let obj2 = fs::read(co2.join("x.obj")).unwrap();
            assert!(!obj2.windows(3).any(|w| w == b"co1"), "co2/x.obj leaked co1 for {extra:?}");
            assert!(obj2.windows(3).any(|w| w == b"co2"), "co2/x.obj missing co2 for {extra:?}");
            let _ = fs::remove_file(co1.join("x.obj"));
            let _ = fs::remove_file(co2.join("x.obj"));
        }
        let _ = fs::remove_dir_all(work.parent().unwrap());
    }

    #[test]
    fn real_clang_cl_recorded_cmdline_comp_dir_and_gcodeview_g0_ordering() {
        let Some(cc) = require_clang_cl("real_clang_cl_recorded_cmdline_comp_dir_and_gcodeview_g0_ordering") else {
            return;
        };
        let (repo, work) = temp_repo("rec-gv");
        let (co1, co2) = (work.join("co1"), work.join("co2"));
        fs::create_dir_all(&co1).unwrap();
        fs::create_dir_all(&co2).unwrap();
        fs::write(co1.join("x.cc"), "int f() { return 42; }\n").unwrap();
        fs::write(co2.join("x.cc"), "int f() { return 42; }\n").unwrap();
        let env = pinned_env(&work);
        let ctx1 = ActionExecCtx { cwd: co1.clone(), env: env.clone(), ..ActionExecCtx::from_current_process() };
        let ctx2 = ActionExecCtx { cwd: co2.clone(), env: env.clone(), ..ActionExecCtx::from_current_process() };

        // P2-R3-2: /Z7 and /Zi with -fdebug-compilation-dir=. still embed cwd via -fcoverage-compilation-dir.
        for dbg in ["/Z7", "/Zi"] {
            let args = sv(&[&cc, "/nologo", "/c", "/Brepro", dbg, "-fdebug-compilation-dir=.", "/Fox.obj", "x.cc"]);
            let ActionLookupOutcome::Miss(m1) = ActionCache::lookup_in_ctx(&repo.pool, &repo.db, &args, &ctx1, None).unwrap()
            else {
                panic!("expected miss in co1 for {dbg}");
            };
            run_cc(&co1, &args, &env);
            let obj1 = fs::read(co1.join("x.obj")).unwrap();
            assert!(ActionCache::store_prepared(&repo.pool, &repo.db, &m1).unwrap().is_some());
            assert!(
                matches!(
                    ActionCache::lookup_in_ctx(&repo.pool, &repo.db, &args, &ctx2, None).unwrap(),
                    ActionLookupOutcome::Miss(_)
                ),
                "co2 must miss for {dbg} -fdebug-compilation-dir=."
            );
            run_cc(&co2, &args, &env);
            let obj2 = fs::read(co2.join("x.obj")).unwrap();
            assert_ne!(obj1, obj2, "{dbg} -fdebug-compilation-dir=. outputs must differ across checkouts");
            assert!(!obj2.windows(3).any(|w| w == b"co1"), "co2/x.obj leaked co1 for {dbg}");
            let _ = fs::remove_file(co1.join("x.obj"));
            let _ = fs::remove_file(co2.join("x.obj"));
        }

        // /Z7 -ffile-compilation-dir=. stays checkout-portable with identical bytes.
        let file_cd = sv(&[&cc, "/nologo", "/c", "/Brepro", "/Z7", "-ffile-compilation-dir=.", "/Fox.obj", "x.cc"]);
        let ActionLookupOutcome::Miss(mf) = ActionCache::lookup_in_ctx(&repo.pool, &repo.db, &file_cd, &ctx1, None).unwrap()
        else {
            panic!("expected miss in co1 for -ffile-compilation-dir=.");
        };
        run_cc(&co1, &file_cd, &env);
        assert!(ActionCache::store_prepared(&repo.pool, &repo.db, &mf).unwrap().is_some());
        assert!(
            matches!(
                ActionCache::lookup_in_ctx(&repo.pool, &repo.db, &file_cd, &ctx2, None).unwrap(),
                ActionLookupOutcome::Hit { .. }
            ),
            "co2 must hit for /Z7 -ffile-compilation-dir=."
        );
        let cached = fs::read(co2.join("x.obj")).unwrap();
        fs::remove_file(co2.join("x.obj")).unwrap();
        run_cc(&co2, &file_cd, &env);
        assert_eq!(cached, fs::read(co2.join("x.obj")).unwrap(), "cached bytes must match fresh co2 compile");

        // P3-R3-1: -gcodeview paired with /clang:-g0 in either order must still miss on output path change.
        // Older clang-cl builds omit .debug$S when -gcodeview is paired with /clang:-g0 without /Z7;
        // newer builds (22+/23+) still emit S_OBJNAME containing the output filename.
        for pair in [["-gcodeview", "/clang:-g0"], ["/clang:-g0", "-gcodeview"], ["/Z7", "-gcodeview"]] {
            let a = sv(&[&cc, "/nologo", "/c", "/Brepro", pair[0], pair[1], "/Foaaaa.obj", "x.cc"]);
            let b = sv(&[&cc, "/nologo", "/c", "/Brepro", pair[0], pair[1], "/Fobbbb.obj", "x.cc"]);
            let ActionLookupOutcome::Miss(ma) = ActionCache::lookup_in_ctx(&repo.pool, &repo.db, &a, &ctx1, None).unwrap() else {
                panic!("expected miss aaaa for {pair:?}");
            };
            run_cc(&co1, &a, &env);
            assert!(ActionCache::store_prepared(&repo.pool, &repo.db, &ma).unwrap().is_some());
            assert!(
                matches!(
                    ActionCache::lookup_in_ctx(&repo.pool, &repo.db, &b, &ctx1, None).unwrap(),
                    ActionLookupOutcome::Miss(_)
                ),
                "bbbb must miss for {pair:?}"
            );
            run_cc(&co1, &b, &env);
            let aaaa = fs::read(co1.join("aaaa.obj")).unwrap();
            let bbbb = fs::read(co1.join("bbbb.obj")).unwrap();
            assert!(!bbbb.windows(8).any(|w| w == b"aaaa.obj"), "bbbb.obj leaked aaaa.obj for {pair:?}");
            if pair[0] == "/Z7" || aaaa.windows(8).any(|w| w == b"aaaa.obj") {
                assert_ne!(aaaa, bbbb, "outputs must differ for {pair:?}");
            }
            let _ = fs::remove_file(co1.join("aaaa.obj"));
            let _ = fs::remove_file(co1.join("bbbb.obj"));
        }

        let _ = fs::remove_dir_all(work.parent().unwrap());
    }

    #[test]
    fn clang_gnu_driver_targeting_msvc_enforces_codeview_and_msvc_env_hashing() {
        let work = std::env::temp_dir().join(format!("layr-clang-msvc-{}", std::process::id()));
        let _ = fs::remove_dir_all(&work);
        fs::create_dir_all(&work).unwrap();
        fs::write(work.join("a.cc"), "int f() { return 1; }\n").unwrap();
        let db = layr_core::ProjectDb::open(work.join("meta.sqlite")).unwrap();

        let args = sv(&["--target=x86_64-pc-windows-msvc", "-c", "-g", "a.cc", "-o", "a.obj"]);
        let p = parse_cacheable_compile(&db, "clang++", &args, &work).unwrap();
        assert!(p.msvc_target);
        assert!(p.key_output_spelling, "clang++ targeting MSVC with -g emits CodeView S_OBJNAME");
        assert!(p.recorded_args.is_some(), "clang++ targeting MSVC with -g records command line in CodeView");
        assert!(!direct_pinned(p.msvc_pins, &BTreeMap::new()), "unpinned MSVC target must not allow direct mode");

        // Bare -g0 on GNU-driver clang++ disables debug info (unlike clang-cl).
        let args_g0 = sv(&["--target=x86_64-pc-windows-msvc", "-c", "-g", "-g0", "a.cc", "-o", "a.obj"]);
        let p_g0 = parse_cacheable_compile(&db, "clang++", &args_g0, &work).unwrap();
        assert!(!p_g0.key_output_spelling && p_g0.recorded_args.is_none());

        // INCLUDE env var changes compile_key for clang++ targeting MSVC.
        let ctx1 = ActionExecCtx {
            cwd: work.clone(),
            env: BTreeMap::from([("INCLUDE".into(), r"C:\sdk1\include".into())]),
            disable_direct: false,
            action_cache_max_bytes: None,
        };
        let ctx2 = ActionExecCtx {
            cwd: work.clone(),
            env: BTreeMap::from([("INCLUDE".into(), r"C:\sdk2\include".into())]),
            disable_direct: false,
            action_cache_max_bytes: None,
        };
        let k1 = super::super::compile_key(b"test", "clang++\x0019", &p, &ctx1, true, None).finalize();
        let k2 = super::super::compile_key(b"test", "clang++\x0019", &p, &ctx2, true, None).finalize();
        assert_ne!(k1, k2, "INCLUDE env var must affect key for clang++ targeting MSVC");
        let _ = fs::remove_dir_all(&work);
    }
}
