//! Flag classification and keys for Chromium compile commands (GN, macOS arm64).
use super::*;
use layr_core::Repo;
use std::fs;
use std::process::Command;

// The flags of one Blink compile that are not -I, -D or -W, in GN order.
// Paths are relative to an out-dir two levels below the checkout.
const CHROMIUM_FLAGS: &[&str] = &[
    "-fno-delete-null-pointer-checks",
    "-fno-strict-overflow",
    "-fno-ident",
    "-fno-math-errno",
    "-fno-strict-aliasing",
    "-fstack-protector",
    "-fdiagnostics-show-inlining-chain",
    "-fcolor-diagnostics",
    "-fmerge-all-constants",
    "-fcrash-diagnostics-dir=../../tools/clang/crashreports",
    "-fno-lifetime-dse",
    "-mllvm",
    "-instcombine-lower-dbg-declare=0",
    "-mllvm",
    "-split-threshold-for-reg-with-hint=0",
    "-ffp-contract=off",
    "-fcomplete-member-pointers",
    "--target=arm64-apple-macos",
    "-mno-outline",
    "-no-canonical-prefixes",
    "-ffile-compilation-dir=.",
    "--warning-suppression-mappings=../../build/config/warning_suppression.txt",
    "-fno-omit-frame-pointer",
    "-ftrivial-auto-var-init=pattern",
    "-mmacos-version-min=13.0",
    "-fsanitize=array-bounds",
    "-fsanitize=return",
    "-fsanitize-trap=array-bounds",
    "-fsanitize-trap=return",
    "-fsanitize-ignore-for-ubsan-feature=array-bounds",
    "-fsanitize-ignore-for-ubsan-feature=return",
    "-fvisibility=hidden",
    "-O2",
    "-g0",
    "-std=c++23",
    "-fno-exceptions",
    "-fno-rtti",
    "-nostdinc++",
    "-isystem../../third_party/libc++/src/include",
    "-fvisibility-inlines-hidden",
    "-fmodule-name=//third_party/blink/renderer/core:core_hot_Private",
    "-Wall",
    "-Wno-unused-variable",
    "-Wexit-time-destructors",
    "-Wno-#warnings",
    "-Werror=return-type",
    "-Xclang",
    "-sys-header-deps",
    "-I../..",
    "-DNDEBUG",
];
// Flags whose value is the next argument.
const PAIRS: &[&str] = &["-mllvm", "-Xclang"];
const SUPPRESSIONS: &str = "../../build/config/warning_suppression.txt";

struct Checkout {
    repo: Repo,
    root: PathBuf,
}

impl Checkout {
    fn new(name: &str) -> Self {
        let root = std::env::temp_dir().join(format!("layr-cc-flags-{name}-{}", rand::random::<u64>()));
        let repo = Repo::init(root.join("home"), "chromium").unwrap();
        for dir in [".git", "src", "build/config", "out/A/obj", "out/B/obj"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        std::fs::write(root.join("src/a.h"), "#define VALUE 7\n").unwrap();
        std::fs::write(root.join("src/a.cc"), "#include \"a.h\"\nint value() { return VALUE; }\n").unwrap();
        std::fs::write(root.join("build/config/warning_suppression.txt"), "[unused-variable]\nsrc:*/third_party/*\n").unwrap();
        Self { repo, root }
    }

    fn out(&self, name: &str) -> PathBuf {
        self.root.join("out").join(name)
    }

    // Look up, compile on a miss and store, as the daemon client does.
    fn build(&self, cwd: &Path, args: &[String]) -> Result<&'static str, String> {
        let ctx = ActionExecCtx { cwd: cwd.to_owned(), ..ActionExecCtx::from_current_process() };
        match ActionCache::lookup_in_ctx(&self.repo.pool, &self.repo.db, args, &ctx, None).unwrap() {
            ActionLookupOutcome::Hit { .. } => Ok("hit"),
            ActionLookupOutcome::Miss(miss) => {
                compile(cwd, args);
                assert!(ActionCache::store_prepared(&self.repo.pool, &self.repo.db, &miss).unwrap().is_some());
                Ok("miss")
            }
            ActionLookupOutcome::Passthrough { reason } => Err(reason),
        }
    }

    fn parse(&self, args: &[String]) -> Result<ParsedCompile, String> {
        self.parse_all(args).map_err(|v| v.join("; "))
    }

    fn parse_all(&self, args: &[String]) -> Result<ParsedCompile, Vec<String>> {
        parse_cacheable_compile(&self.repo.db, &args[0], &args[1..], &self.out("A"))
    }
}

impl Drop for Checkout {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn compile(cwd: &Path, args: &[String]) {
    let out = Command::new(&args[0]).args(&args[1..]).current_dir(cwd).output().unwrap();
    assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
}

fn command(compiler: &str, flags: &[&str]) -> Vec<String> {
    let mut args = vec![compiler.to_string(), "-MMD".into(), "-MF".into(), "obj/a.o.d".into()];
    args.extend(flags.iter().map(|f| f.to_string()));
    args.extend(["-c", "../../src/a.cc", "-o", "obj/a.o"].map(String::from));
    args
}

fn without(flags: &[&str], index: usize) -> Vec<String> {
    let mut args = command("clang++", flags);
    let at = 4 + index;
    let pair = PAIRS.contains(&flags[index]);
    args.drain(at..at + if pair { 2 } else { 1 });
    args
}

// A stub that stands in for Chromium's Clang, which knows flags that the
// system compiler rejects. It writes a deterministic object and depfile and
// fails if an -mllvm value reaches it as an input file.
fn stub_compiler(dir: &Path) -> String {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join("clang++");
    std::fs::write(
        &path,
        r#"#!/bin/sh
mode=; out=; mf=; src=; supp=; tgt=; prev=; md=
for a in "$@"; do
  case "$prev" in
    -o) out=$a; prev=; continue ;;
    -MF) mf=$a; prev=; continue ;;
    -MQ|-MT) tgt=$a; prev=; continue ;;
    -isysroot|-Xclang) prev=; continue ;;
    -mllvm) case "$a" in -*) ;; *) echo "bad -mllvm value $a" >&2; exit 7 ;; esac; prev=; continue ;;
  esac
  case "$a" in
    --version) echo "layr test stub clang 1.0"; exit 0 ;;
    -E) mode=E ;;
    -c) mode=C ;;
    -o|-MF|-MQ|-MT|-mllvm|-isysroot|-Xclang) prev=$a ;;
    -MD|-MMD|-M) md=1 ;;
    --warning-suppression-mappings=*) supp=${a#*=} ;;
    -*) ;;
    *) if [ -n "$src" ]; then echo "second input $a" >&2; exit 8; fi; src=$a ;;
  esac
done
[ -n "$tgt" ] || tgt=$out
if [ -n "$md" ] && [ -n "$mf" ]; then printf '%s: %s %s\n' "$tgt" "$src" "$(dirname "$src")/a.h" > "$mf"; fi
case "$mode" in
  E) cat "$src" "$(dirname "$src")/a.h" ;;
  C) { echo OBJ; cat "$src" "$(dirname "$src")/a.h"; if [ -n "$supp" ]; then cat "$supp"; fi; } > "$out" ;;
  *) exit 1 ;;
esac
"#,
    )
    .unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path.display().to_string()
}

fn system_clang() -> bool {
    Command::new("clang").arg("--version").output().is_ok_and(|o| o.status.success())
}

#[test]
fn chromium_flags_are_accepted_and_keyed_verbatim() {
    let checkout = Checkout::new("parse");
    let args = command("clang++", CHROMIUM_FLAGS);
    let parsed = checkout.parse(&args).unwrap();
    // -mllvm and -Xclang values are flag arguments, never inputs.
    assert_eq!(parsed.input_file, Path::new("../../src/a.cc"));
    let digest = blake3::hash(&std::fs::read(checkout.out("A").join(SUPPRESSIONS)).unwrap()).to_hex();
    let mut expected: Vec<String> = CHROMIUM_FLAGS.iter().map(|f| f.to_string()).collect();
    let mapping = expected.iter().position(|f| f.starts_with("--warning-suppression-mappings=")).unwrap();
    expected[mapping] = format!("--warning-suppression-mappings=blake3:{digest}");
    expected.push("../../src/a.cc".into());
    assert_eq!(parsed.canonical_args, expected);
    // The preprocessor sees the original spelling, so the replayed depfile is the compiler's.
    assert!(parsed.preprocess_args.iter().any(|a| a.ends_with(SUPPRESSIONS)));

    // Removing any one flag changes the key.
    let version = "clang++\0stub";
    let ctx = ActionExecCtx { cwd: checkout.out("A"), ..ActionExecCtx::from_current_process() };
    let source = blake3::hash(b"");
    let key = |args: &[String]| compute_direct_key(version, &checkout.parse(args).unwrap(), &source, &ctx);
    let full = key(&args);
    for (index, flag) in CHROMIUM_FLAGS.iter().enumerate() {
        if CHROMIUM_FLAGS.get(index.wrapping_sub(1)).is_some_and(|prev| PAIRS.contains(prev)) {
            continue;
        }
        assert_ne!(key(&without(CHROMIUM_FLAGS, index)), full, "{flag} is not in the key");
    }
    // Values are part of the key.
    for (a, b) in [
        ("-fmodule-name=//a:b", "-fmodule-name=//a:c"),
        ("-fcrash-diagnostics-dir=a", "-fcrash-diagnostics-dir=b"),
        ("-ffp-contract=off", "-ffp-contract=fast"),
        ("-mmacos-version-min=13.0", "-mmacos-version-min=14.0"),
        ("-fsanitize=array-bounds", "-fsanitize=return"),
        ("-Wno-unused-variable", "-Wno-unused-function"),
    ] {
        assert_ne!(key(&command("clang++", &[a])), key(&command("clang++", &[b])), "{a} vs {b}");
    }
    // A direct hit replays a depfile that names the file, so its spelling is in the
    // direct key. The object depends only on the contents and stays shared.
    let copy = checkout.root.join("build/config/copy.txt");
    std::fs::copy(checkout.out("A").join(SUPPRESSIONS), &copy).unwrap();
    let spelled = |path: &str| command("clang++", &[&format!("--warning-suppression-mappings={path}")]);
    let (original, copied) = (spelled(SUPPRESSIONS), spelled("../../build/config/copy.txt"));
    assert_ne!(key(&original), key(&copied));
    assert_eq!(checkout.parse(&original).unwrap().canonical_args, checkout.parse(&copied).unwrap().canonical_args);
    let mllvm = |v: &str| key(&command("clang++", &["-mllvm", v]));
    assert_ne!(mllvm("-split-threshold-for-reg-with-hint=0"), mllvm("-split-threshold-for-reg-with-hint=1"));
}

#[test]
fn unknown_and_unsafe_flags_pass_through_with_the_first_flag() {
    let checkout = Checkout::new("reject");
    let cases: &[(&[&str], &str)] = &[
        (&["-fno-new-unknown-flag"], "unsupported flag -fno-new-unknown-flag"),
        (&["-mllvm", "-info-output-file=stats.txt"], "unsupported flag -mllvm -info-output-file=stats.txt"),
        (&["-ivfsoverlay", "overlay.yaml"], "unsupported flag -ivfsoverlay"),
        (&["-Xclang", "-add-plugin"], "unsupported flag -Xclang -add-plugin"),
        (&["-Xclang", "-sys-header-deps=1"], "unsupported flag -Xclang -sys-header-deps=1"),
        (&["-xassembler-with-cpp"], "unsupported flag -xassembler-with-cpp"),
        (&["-x", "assembler"], "unsupported flag -x assembler"),
        (&["-Wp,-MD,extra.d"], "unsupported flag -Wp,-MD,extra.d"),
        (&["-Wa,--gdwarf-5"], "unsupported flag -Wa,--gdwarf-5"),
        (&["-Wl,-dead_strip"], "unsupported flag -Wl,-dead_strip"),
        (&["-W"], "unsupported flag -W"),
        (&["-fsanitize=address"], "unsupported flag -fsanitize=address"),
        (&["-fsanitize=array-bounds,cfi"], "unsupported flag -fsanitize=array-bounds,cfi"),
        (&["-ffp-contract=bogus"], "unsupported flag -ffp-contract=bogus"),
        (&["-mmacos-version-min=13.0;x"], "unsupported flag -mmacos-version-min=13.0;x"),
        (&["-fmodules"], "unsupported flag -fmodules"),
        (&["-fprofile-list=list.txt"], "unsupported flag -fprofile-list=list.txt"),
        (&["--warning-suppression-mappings=missing.txt"], "unreadable file in --warning-suppression-mappings="),
        (&["-fthinlto-index=a.thinlto.bc"], "unsupported flag -fthinlto-index=a.thinlto.bc"),
        (&["-mllvm", "-pgo-cold-func-opt=bogus"], "unsupported flag -mllvm -pgo-cold-func-opt=bogus"),
    ];
    let gcc = command("g++", &["-no-canonical-prefixes"]);
    assert_eq!(checkout.parse(&gcc).err().as_deref(), Some("unsupported flag -no-canonical-prefixes"));
    let gcc_lto = command("g++", &["-flto=thin"]);
    assert_eq!(checkout.parse(&gcc_lto).err().as_deref(), Some("unsupported flag -flto=thin"));
    for (flags, reason) in cases {
        assert_eq!(checkout.parse(&command("clang++", flags)).err().as_deref(), Some(*reason), "{flags:?}");
    }
    // Multiple unsupported flags in one compile are ALL reported while counting as 1 passthrough.
    assert_eq!(
        checkout.parse_all(&command("clang++", &["-fno-ident", "-fnew-flag", "-fnewer-flag"])).unwrap_err(),
        vec!["unsupported flag -fnew-flag".to_string(), "unsupported flag -fnewer-flag".to_string()]
    );
    let long = format!("-f{}", "x".repeat(300));
    assert!(checkout.parse(&command("clang++", &[&long])).unwrap_err().len() < 160);

    // The reasons reach the lookup result and the stats file (1 passthrough, both reasons recorded).
    let a = checkout.out("A");
    assert_eq!(
        checkout.build(&a, &command("clang++", &["-fno-new-unknown-flag", "-fsecond-unknown"])),
        Err("unsupported flag -fno-new-unknown-flag; unsupported flag -fsecond-unknown".into())
    );
    let mut no_c = command("clang++", &[]);
    no_c.retain(|arg| arg != "-c");
    assert_eq!(checkout.build(&a, &no_c), Err("no -c".into()));
    let stats = ActionCache::stats(&checkout.repo.db).unwrap();
    assert_eq!(stats.passthroughs, 2);
    assert_eq!(
        stats.passthrough_reasons,
        BTreeMap::from([
            ("unsupported flag -fno-new-unknown-flag".into(), 1),
            ("unsupported flag -fsecond-unknown".into(), 1),
            ("no -c".into(), 1),
        ])
    );
}

#[test]
fn passthrough_reasons_are_bounded() {
    let checkout = Checkout::new("bounded");
    for n in 0..MAX_PASSTHROUGH_REASONS + 5 {
        bump_counter(&checkout.repo.db, CounterKind::Passthrough(&[format!("unsupported flag -f{n}")])).unwrap();
    }
    bump_counter(&checkout.repo.db, CounterKind::Passthrough(&["unsupported flag -f0".into()])).unwrap();
    let reasons = ActionCache::stats(&checkout.repo.db).unwrap().passthrough_reasons;
    assert_eq!(reasons.len(), MAX_PASSTHROUGH_REASONS + 1);
    assert_eq!(reasons["unsupported flag -f0"], 2);
    assert_eq!(reasons[OTHER_PASSTHROUGH_REASON], 5);
}

// Stub compiler: the flags only Chromium's Clang knows.
#[test]
fn chromium_command_hits_and_keys_the_suppression_file_contents() {
    let checkout = Checkout::new("stub");
    let compiler = stub_compiler(&checkout.root);
    let a = checkout.out("A");
    let args = command(&compiler, CHROMIUM_FLAGS);

    let mut reference = args.clone();
    *reference.last_mut().unwrap() = "obj/reference.o".into();
    compile(&a, &reference);
    assert_eq!(checkout.build(&a, &args), Ok("miss"));
    std::fs::remove_file(a.join("obj/a.o")).unwrap();
    assert_eq!(checkout.build(&a, &args), Ok("hit"));
    let object = std::fs::read(a.join("obj/a.o")).unwrap();
    assert_eq!(object, std::fs::read(a.join("obj/reference.o")).unwrap());

    // Other suppression contents, same path: a miss and a new object.
    std::fs::write(a.join(SUPPRESSIONS), "[unused-variable]\nsrc:*/v8/*\n").unwrap();
    assert_eq!(checkout.build(&a, &args), Ok("miss"));
    assert_ne!(std::fs::read(a.join("obj/a.o")).unwrap(), object);
    assert_eq!(checkout.build(&a, &args), Ok("hit"));
}

// System Clang: every flag of the list that it accepts, plus a real SDK on macOS.
fn real_flags(sdk: &mut String) -> Vec<&str> {
    let mut flags = vec![
        "-fno-delete-null-pointer-checks",
        "-fno-strict-overflow",
        "-fno-ident",
        "-fstack-protector",
        "-fmerge-all-constants",
        "-fcrash-diagnostics-dir=../../crashreports",
        "-ffp-contract=off",
        "-fcomplete-member-pointers",
        "-no-canonical-prefixes",
        "-ftrivial-auto-var-init=pattern",
        "-fsanitize=array-bounds",
        "-fsanitize=return",
        "-fsanitize-trap=array-bounds",
        "-fsanitize-trap=return",
        "-fmodule-name=//src:a",
        "-ffile-compilation-dir=.",
        "-Wno-unused-variable",
        "-Wexit-time-destructors",
        // Full debug info: with -ffile-compilation-dir=. the object must not hold the out-dir.
        "-O2",
        "-g",
        "-I../../src",
    ];
    if cfg!(target_os = "macos")
        && let Ok(out) = Command::new("xcrun").arg("--show-sdk-path").output()
    {
        *sdk = String::from_utf8_lossy(&out.stdout).trim().to_string();
        flags.extend(["--target=arm64-apple-macos", "-mno-outline", "-mmacos-version-min=13.0", "-isysroot"]);
        flags.push(sdk.as_str());
    }
    flags
}

#[test]
fn second_out_dir_hits_with_its_own_depfile() {
    if !system_clang() {
        return;
    }
    let checkout = Checkout::new("outdirs");
    let mut sdk = String::new();
    let args = command("clang++", &real_flags(&mut sdk));
    let (a, b) = (checkout.out("A"), checkout.out("B"));
    // Relative paths make the two depfiles equal, so this compares only content.
    assert_eq!(checkout.build(&a, &args), Ok("miss"));
    assert_eq!(checkout.build(&b, &args), Ok("hit"));
    let restored = (std::fs::read(b.join("obj/a.o")).unwrap(), std::fs::read_to_string(b.join("obj/a.o.d")).unwrap());
    assert!(restored.1.contains("../../src/a.h"), "{}", restored.1);
    compile(&b, &args);
    let uncached = (std::fs::read(b.join("obj/a.o")).unwrap(), std::fs::read_to_string(b.join("obj/a.o.d")).unwrap());
    assert_eq!(restored, uncached);
    let stats = ActionCache::stats(&checkout.repo.db).unwrap();
    assert_eq!((stats.hits, stats.misses, stats.passthroughs), (1, 1, 0));
}

#[test]
fn sysroot_and_isystem_header_edits_miss() {
    if !system_clang() {
        return;
    }
    let checkout = Checkout::new("headers");
    let root = &checkout.root;
    std::fs::create_dir_all(root.join("sdk/usr/include")).unwrap();
    std::fs::create_dir_all(root.join("sys")).unwrap();
    std::fs::write(root.join("sdk/usr/include/sdk_value.h"), "#define SDK_VALUE 1\n").unwrap();
    std::fs::write(root.join("sys/sys_value.h"), "#define SYS_VALUE 2\n").unwrap();
    std::fs::write(
        root.join("src/a.c"),
        "#include <sdk_value.h>\n#include <sys_value.h>\nint value(void) { return SDK_VALUE + SYS_VALUE; }\n",
    )
    .unwrap();
    // Darwin searches <-isysroot>/usr/include. Other targets use --sysroot for that.
    let sysroot: &[&str] = if cfg!(target_os = "macos") { &["-isysroot", "../../sdk"] } else { &["--sysroot=../../sdk"] };
    let mut args = command("clang", &[sysroot, &["-isystem", "../../sys", "-fno-ident", "-Wno-unused-variable"]].concat());
    let input = args.iter().position(|a| a == "../../src/a.cc").unwrap();
    args[input] = "../../src/a.c".into();
    let a = checkout.out("A");
    let object = || std::fs::read(a.join("obj/a.o")).unwrap();

    assert_eq!(checkout.build(&a, &args), Ok("miss"));
    assert_eq!(checkout.build(&a, &args), Ok("hit"));
    let first = object();
    std::fs::write(root.join("sdk/usr/include/sdk_value.h"), "#define SDK_VALUE 100\n").unwrap();
    assert_eq!(checkout.build(&a, &args), Ok("miss"));
    let second = object();
    assert_ne!(first, second);
    assert_eq!(checkout.build(&a, &args), Ok("hit"));
    std::fs::write(root.join("sys/sys_value.h"), "#define SYS_VALUE 200\n").unwrap();
    assert_eq!(checkout.build(&a, &args), Ok("miss"));
    assert_ne!(object(), second);
    assert_eq!(checkout.build(&a, &args), Ok("hit"));
}

// GN system_headers_in_deps: the depfile also lists system headers. A hit must
// replay that depfile, and the flag must not share entries with commands without it.
#[test]
fn sys_header_deps_depfile_is_cached_and_keyed() {
    if !system_clang() {
        return;
    }
    let checkout = Checkout::new("sysdeps");
    let root = &checkout.root;
    std::fs::create_dir_all(root.join("sys")).unwrap();
    std::fs::write(root.join("sys/sys_value.h"), "#define SYS_VALUE 2\n").unwrap();
    std::fs::write(
        root.join("src/a.c"),
        "#include <sys_value.h>\n#include \"a.h\"\nint value(void) { return SYS_VALUE + VALUE; }\n",
    )
    .unwrap();
    let c_command = |flags: &[&str]| {
        let mut args = command("clang", &[&["-isystem", "../../sys", "-fno-ident", "-ffile-compilation-dir=."], flags].concat());
        let input = args.iter().position(|a| a == "../../src/a.cc").unwrap();
        args[input] = "../../src/a.c".into();
        args
    };
    let with = c_command(&["-Xclang", "-sys-header-deps"]);
    let (a, b) = (checkout.out("A"), checkout.out("B"));
    let outputs =
        |dir: &Path| (std::fs::read(dir.join("obj/a.o")).unwrap(), std::fs::read_to_string(dir.join("obj/a.o.d")).unwrap());

    assert_eq!(checkout.build(&a, &with), Ok("miss"));
    assert_eq!(checkout.build(&b, &with), Ok("hit"));
    let restored = outputs(&b);
    assert!(restored.1.contains("sys_value.h") && restored.1.contains("a.h"), "{}", restored.1);
    compile(&b, &with);
    assert_eq!(restored, outputs(&b));
    // An edit of the system header misses, then hits again.
    std::fs::write(root.join("sys/sys_value.h"), "#define SYS_VALUE 20\n").unwrap();
    assert_eq!(checkout.build(&a, &with), Ok("miss"));
    assert_ne!(outputs(&a).0, restored.0);
    assert_eq!(checkout.build(&b, &with), Ok("hit"));

    // Without the flag -MMD leaves the system header out. That is a separate entry.
    let without_flag = c_command(&[]);
    assert_eq!(checkout.build(&b, &without_flag), Ok("miss"));
    assert!(!outputs(&b).1.contains("sys_value.h"), "{}", outputs(&b).1);
    assert_eq!(checkout.build(&a, &without_flag), Ok("hit"));
    assert!(!outputs(&a).1.contains("sys_value.h"), "{}", outputs(&a).1);
    let stats = ActionCache::stats(&checkout.repo.db).unwrap();
    assert_eq!((stats.hits, stats.misses, stats.passthroughs), (3, 3, 0));
}

const OBJC_FLAGS: &[&str] = &["-fobjc-arc", "-fno-objc-arc-exceptions", "-fobjc-weak", "-fblocks", "-xobjective-c"];

fn objc_command(compiler: &str, flags: &[&str]) -> Vec<String> {
    let mut args = command(compiler, flags);
    let input = args.iter().position(|a| a == "../../src/a.cc").unwrap();
    args[input] = "../../src/a.m".into();
    args
}

#[test]
fn objective_c_flags_are_cached_and_keyed() {
    let checkout = Checkout::new("objc");
    std::fs::write(
        checkout.root.join("src/a.m"),
        r#"#include "a.h"
__attribute__((objc_root_class)) @interface Box { id item; } - (int)value; @end
@implementation Box - (int)value { int (^block)(void) = ^{ return VALUE; }; return block(); } @end
"#,
    )
    .unwrap();
    let args = objc_command("clang", OBJC_FLAGS);
    let parsed = checkout.parse(&args).unwrap();
    let mut expected: Vec<String> = OBJC_FLAGS.iter().map(|f| f.to_string()).collect();
    expected.push("../../src/a.m".into());
    assert_eq!(parsed.canonical_args, expected);
    assert_eq!(parsed.preprocess_args, expected);

    let version = "clang\0stub";
    let ctx = ActionExecCtx { cwd: checkout.out("A"), ..ActionExecCtx::from_current_process() };
    let source = blake3::hash(b"");
    let key = |args: &[String]| compute_direct_key(version, &checkout.parse(args).unwrap(), &source, &ctx);
    let full = key(&args);
    for (index, flag) in OBJC_FLAGS.iter().enumerate() {
        let mut flags = OBJC_FLAGS.to_vec();
        flags.remove(index);
        assert_ne!(key(&objc_command("clang", &flags)), full, "{flag} is not in the key");
    }
    assert_ne!(key(&objc_command("clang", &["-fobjc-arc"])), key(&objc_command("clang", &["-fno-objc-arc"])));

    if !cfg!(target_os = "macos") || !system_clang() {
        return;
    }
    let a = checkout.out("A");
    assert_eq!(checkout.build(&a, &args), Ok("miss"));
    let object = std::fs::read(a.join("obj/a.o")).unwrap();
    std::fs::remove_file(a.join("obj/a.o")).unwrap();
    assert_eq!(checkout.build(&a, &args), Ok("hit"));
    assert_eq!(std::fs::read(a.join("obj/a.o")).unwrap(), object);
    let stats = ActionCache::stats(&checkout.repo.db).unwrap();
    assert_eq!((stats.hits, stats.misses, stats.passthroughs), (1, 1, 0));
}

// Two commands from `ninja -t commands` (Chromium, macOS arm64), with fewer -D and -W flags.
const ICU_FLAGS: &str = "-DU_COMMON_IMPLEMENTATION -DCR_CLANG_REVISION=\"llvmorg-23-init-19482-g53d18800-1\" -DNDEBUG -I../.. \
    -Igen -fno-delete-null-pointer-checks -fno-strict-overflow -fno-ident -fno-math-errno \
    -fno-strict-aliasing -fstack-protector -fcolor-diagnostics -fdiagnostics-show-inlining-chain \
    -fmerge-all-constants -fcrash-diagnostics-dir=../clang-crashreports -fno-lifetime-dse -mllvm \
    -instcombine-lower-dbg-declare=0 -mllvm -split-threshold-for-reg-with-hint=0 -ffp-contract=off \
    -fcomplete-member-pointers --target=arm64-apple-macos -mno-outline -Wno-builtin-macro-redefined \
    -D__DATE__= -D__TIME__= -D__TIMESTAMP__= -ffile-compilation-dir=. -no-canonical-prefixes \
    --warning-suppression-mappings=../../build/config/warning_suppression.txt \
    -ftrivial-auto-var-init=pattern -O2 -fno-omit-frame-pointer -g0 -isysroot ../../build/sdk \
    -mmacos-version-min=13.0 -fsanitize=array-bounds -fsanitize-trap=array-bounds \
    -fsanitize-ignore-for-ubsan-feature=array-bounds -Wno-unsafe-buffer-usage-in-static-sized-array \
    -fsanitize=return -fsanitize-trap=return -fsanitize-ignore-for-ubsan-feature=return -fvisibility=hidden \
    -Wheader-hygiene -Wall -Wno-c++11-narrowing -Werror -std=c++23 -Wno-trigraphs -fno-exceptions \
    -nostdinc++ -isystem../../third_party/libc++/src/include -isystem../../third_party/libc++abi/src/include \
    -fvisibility-inlines-hidden -frtti -Wno-invalid-offsetof \
    -fmodule-name=//third_party/icu:icuuc_private_Private";
const LIBCXXABI_FLAGS: &str = "-DLIBCXXABI_SILENT_TERMINATE -D_LIBCPP_CONSTINIT=constinit -DNDEBUG -I../../third_party/libc++/src/src \
    -I../.. -Igen -fno-delete-null-pointer-checks -fno-strict-overflow -fno-ident -fno-math-errno \
    -fno-strict-aliasing -fstack-protector -fcolor-diagnostics -fdiagnostics-show-inlining-chain \
    -fmerge-all-constants -fcrash-diagnostics-dir=../clang-crashreports -fno-lifetime-dse -mllvm \
    -instcombine-lower-dbg-declare=0 -mllvm -split-threshold-for-reg-with-hint=0 -ffp-contract=off \
    -fcomplete-member-pointers --target=arm64-apple-macos -mno-outline -Wno-builtin-macro-redefined \
    -D__DATE__= -D__TIME__= -D__TIMESTAMP__= -ffile-compilation-dir=. -no-canonical-prefixes \
    --warning-suppression-mappings=../../build/config/warning_suppression.txt \
    -ftrivial-auto-var-init=pattern -O2 -fno-omit-frame-pointer -g0 -isysroot ../../build/sdk \
    -mmacos-version-min=13.0 -fsanitize=array-bounds -fsanitize-trap=array-bounds \
    -fsanitize-ignore-for-ubsan-feature=array-bounds -Wno-unsafe-buffer-usage-in-static-sized-array \
    -fsanitize=return -fsanitize-trap=return -fsanitize-ignore-for-ubsan-feature=return -Wheader-hygiene \
    -Wall -Werror -fstrict-aliasing -Wundef -Wno-ignored-attributes -fPIC -fvisibility=default -std=c++23 \
    -Wno-trigraphs -nostdinc++ -isystem../../third_party/libc++/src/include \
    -isystem../../third_party/libc++abi/src/include -Wno-invalid-offsetof -fexceptions -frtti -std=c++26 \
    -fmodule-name=//buildtools/third_party/libc++abi:libc++abi_Private";

#[test]
fn chromium_rtti_and_exception_targets_miss_then_hit() {
    for (name, flags) in [("icu", ICU_FLAGS), ("libcxxabi", LIBCXXABI_FLAGS)] {
        let checkout = Checkout::new(name);
        let compiler = stub_compiler(&checkout.root);
        let a = checkout.out("A");
        let args = command(&compiler, &flags.split_whitespace().collect::<Vec<_>>());
        assert_eq!(checkout.build(&a, &args), Ok("miss"), "{name}");
        let object = std::fs::read(a.join("obj/a.o")).unwrap();
        std::fs::remove_file(a.join("obj/a.o")).unwrap();
        assert_eq!(checkout.build(&a, &args), Ok("hit"), "{name}");
        assert_eq!(std::fs::read(a.join("obj/a.o")).unwrap(), object);
    }
}

// The last flag of an on/off pair wins in the compiler, so the key must keep
// the command order. A set of flags would share one object between both orders.
#[test]
fn opposite_flags_are_accepted_and_keyed_in_command_order() {
    let checkout = Checkout::new("order");
    let ctx = ActionExecCtx { cwd: checkout.out("A"), ..ActionExecCtx::from_current_process() };
    let source = blake3::hash(b"");
    let key = |flags: &[&str]| {
        let parsed = checkout.parse(&command("clang++", flags)).unwrap_or_else(|e| panic!("{flags:?}: {e}"));
        compute_direct_key("clang++\0stub", &parsed, &source, &ctx)
    };
    for (a, b) in [
        ("-std=c++23", "-std=c++26"),
        ("-fno-strict-aliasing", "-fstrict-aliasing"),
        ("-fno-exceptions", "-fexceptions"),
        ("-fno-rtti", "-frtti"),
        ("-fno-common", "-fcommon"),
        ("-fno-omit-frame-pointer", "-fomit-frame-pointer"),
        ("-ffunction-sections", "-fno-function-sections"),
        ("-fdata-sections", "-fno-data-sections"),
        ("-fvisibility-inlines-hidden", "-fno-visibility-inlines-hidden"),
        ("-fvisibility=hidden", "-fvisibility=default"),
        ("-fno-math-errno", "-fmath-errno"),
        ("-fno-delete-null-pointer-checks", "-fdelete-null-pointer-checks"),
        ("-fno-strict-overflow", "-fstrict-overflow"),
        ("-fno-ident", "-fident"),
        ("-fmerge-all-constants", "-fno-merge-all-constants"),
        ("-fno-lifetime-dse", "-flifetime-dse"),
        ("-fcomplete-member-pointers", "-fno-complete-member-pointers"),
        ("-fdiagnostics-show-inlining-chain", "-fno-diagnostics-show-inlining-chain"),
        ("-mno-outline", "-moutline"),
        ("-fPIC", "-fno-PIC"),
        ("-fpic", "-fno-pic"),
        ("-fPIE", "-fno-PIE"),
        ("-fpie", "-fno-pie"),
        ("-fobjc-weak", "-fno-objc-weak"),
        ("-fblocks", "-fno-blocks"),
        ("-fno-tree-vectorize", "-ftree-vectorize"),
        ("-fno-vectorize", "-fvectorize"),
        ("-fno-slp-vectorize", "-fslp-vectorize"),
        ("-Wa,--crel,--allow-experimental-crel", "-Wa,--no-crel"),
    ] {
        let keys = [key(&[]), key(&[a]), key(&[b]), key(&[a, b]), key(&[b, a])];
        for (i, x) in keys.iter().enumerate() {
            assert!(!keys[..i].contains(x), "{a} and {b} share a key");
        }
    }

    if !system_clang() {
        return;
    }
    // A real compiler: each order has its own object, and a hit returns that object.
    std::fs::write(checkout.root.join("src/a.cc"), "long value() { return __cplusplus; }\n").unwrap();
    let a = checkout.out("A");
    let old_last = command("clang++", &["-std=c++20", "-std=c++17"]);
    let new_last = command("clang++", &["-std=c++17", "-std=c++20"]);
    let build = |args: &[String], want: &'static str| {
        assert_eq!(checkout.build(&a, args), Ok(want));
        let object = std::fs::read(a.join("obj/a.o")).unwrap();
        std::fs::remove_file(a.join("obj/a.o")).unwrap();
        object
    };
    let (old, new) = (build(&old_last, "miss"), build(&new_last, "miss"));
    assert_ne!(old, new);
    assert_eq!((build(&old_last, "hit"), build(&new_last, "hit")), (old, new));
}

#[test]
fn chromium_x86_isa_signed_zeros_and_ext_tsp_flags_cache_and_distinguish_keys() {
    let checkout = Checkout::new("x86-isa-ext-tsp");
    let compiler = stub_compiler(&checkout.root);
    let a = checkout.out("A");
    let flags = [
        "-mllvm",
        "-enable-ext-tsp-block-placement=1",
        "-fno-signed-zeros",
        "-mmmx",
        "-msse2",
        "-msse3",
        "-mssse3",
        "-msse4.1",
        "-msse4.2",
        "-mavx",
        "-mavx2",
    ];
    let args = command(&compiler, &flags);
    assert_eq!(checkout.build(&a, &args), Ok("miss"));
    let obj = std::fs::read(a.join("obj/a.o")).unwrap();
    std::fs::remove_file(a.join("obj/a.o")).unwrap();
    assert_eq!(checkout.build(&a, &args), Ok("hit"));
    assert_eq!(std::fs::read(a.join("obj/a.o")).unwrap(), obj);

    // Opposite/variant values must produce distinct keys and unknown flags must still pass through.
    let ctx = ActionExecCtx { cwd: a.clone(), ..ActionExecCtx::from_current_process() };
    let src = blake3::hash(b"");
    let key = |f: &[&str]| {
        let p = checkout.parse(&command("clang++", f)).unwrap_or_else(|e| panic!("{f:?}: {e}"));
        compute_direct_key("clang++\0stub", &p, &src, &ctx)
    };
    assert_ne!(key(&["-fno-signed-zeros"]), key(&["-fsigned-zeros"]));
    assert_ne!(key(&["-funwind-tables"]), key(&["-fno-unwind-tables"]));
    assert_ne!(key(&["-fasynchronous-unwind-tables"]), key(&["-fno-asynchronous-unwind-tables"]));
    assert_ne!(key(&["-msse2"]), key(&["-mavx2"]));
    assert_ne!(key(&["-mavx2"]), key(&["-mno-avx2"]));
    assert_ne!(key(&["-mllvm", "-enable-ext-tsp-block-placement=1"]), key(&["-mllvm", "-enable-ext-tsp-block-placement=0"]),);
    assert!(checkout.parse(&command("clang++", &["-mllvm", "-print-after-all"])).is_err());
    assert!(checkout.parse(&command("clang++", &["-mllvm", "-enable-ext-tsp-block-placement=/tmp/x"])).is_err());
    assert!(checkout.parse(&command("clang++", &["-mllvm", "-enable-ext-tsp-block-placement=2"])).is_err());
    assert!(checkout.parse(&command("clang++", &["-mno-bogus-isa"])).is_err());
    // Host-dependent CPU targets must pass through even alongside newly supported flags.
    for host_flag in ["-march=native", "-mcpu=native", "-mtune=native", "-march=native+avx2", "-march="] {
        assert!(checkout.parse(&command("clang++", &["-fno-signed-zeros", "-mavx2", host_flag])).is_err());
    }
    assert!(checkout.parse(&command("clang++", &["-march=x86-64-v3", "-fno-signed-zeros"])).is_ok());

    // Confirm ISA toggles reach preprocess_args so target macros affect preprocessing.
    let parsed_avx = checkout.parse(&command("clang++", &["-msse2", "-mavx2"])).unwrap();
    assert!(parsed_avx.preprocess_args.iter().any(|a| a == "-mavx2"));

    if !system_clang() || !cfg!(target_arch = "x86_64") {
        return;
    }
    // Real clang++: -mavx2 defines __AVX2__ during -E, compiles a distinct object from -mno-avx2,
    // and invalidates when a conditionally included `#ifdef __AVX2__` header changes.
    std::fs::write(checkout.root.join("src/avx2_only.h"), "#define AVX2_LANE 256\n").unwrap();
    std::fs::write(
        checkout.root.join("src/a.cc"),
        "#ifdef __AVX2__\n#include \"avx2_only.h\"\nint lane_width() { return AVX2_LANE; }\n#else\nint lane_width() { return 128; }\n#endif\n",
    ).unwrap();
    let sse = command("clang++", &["-mllvm", "-enable-ext-tsp-block-placement=1", "-fno-signed-zeros", "-msse2", "-mno-avx2"]);
    let avx = command("clang++", &["-mllvm", "-enable-ext-tsp-block-placement=1", "-fno-signed-zeros", "-msse2", "-mavx2"]);
    let compile_and_read = |cmd: &[String], want: &'static str| {
        assert_eq!(checkout.build(&a, cmd), Ok(want));
        let bytes = std::fs::read(a.join("obj/a.o")).unwrap();
        std::fs::remove_file(a.join("obj/a.o")).unwrap();
        bytes
    };
    let (sse_obj, avx_obj) = (compile_and_read(&sse, "miss"), compile_and_read(&avx, "miss"));
    assert_ne!(sse_obj, avx_obj);
    assert_eq!((compile_and_read(&sse, "hit"), compile_and_read(&avx, "hit")), (sse_obj.clone(), avx_obj));

    // Editing avx2_only.h must invalidate -mavx2 while keeping -mno-avx2 warm.
    std::fs::write(checkout.root.join("src/avx2_only.h"), "#define AVX2_LANE 512\n").unwrap();
    assert_eq!(compile_and_read(&sse, "hit"), sse_obj);
    let avx_v2 = compile_and_read(&avx, "miss");
    assert_eq!(compile_and_read(&avx, "hit"), avx_v2);
}

#[test]
fn chromium_linux_crel_and_vectorize_flags_cache_and_distinguish_keys() {
    let checkout = Checkout::new("linux-crel-vec");
    let compiler = stub_compiler(&checkout.root);
    let a = checkout.out("A");
    let linux_flags = [
        "--target=x86_64-unknown-linux-gnu",
        "-m64",
        "-msse3",
        "-fPIC",
        "-fno-delete-null-pointer-checks",
        "-fno-strict-overflow",
        "-fno-ident",
        "-fno-math-errno",
        "-fno-strict-aliasing",
        "-fstack-protector",
        "-funwind-tables",
        "-fasynchronous-unwind-tables",
        "-ffunction-sections",
        "-fdata-sections",
        "-fno-omit-frame-pointer",
        "-Wa,--crel,--allow-experimental-crel",
        "-fno-tree-vectorize",
        "-fno-slp-vectorize",
        "-fno-vectorize",
        "-ffile-compilation-dir=.",
        "-no-canonical-prefixes",
        "-O2",
        "-g0",
        "-Werror",
        "-std=c++23",
        "-fno-exceptions",
        "-fno-rtti",
    ];
    let args = command(&compiler, &linux_flags);
    assert_eq!(checkout.build(&a, &args), Ok("miss"));
    let obj = std::fs::read(a.join("obj/a.o")).unwrap();
    std::fs::remove_file(a.join("obj/a.o")).unwrap();
    assert_eq!(checkout.build(&a, &args), Ok("hit"));
    assert_eq!(std::fs::read(a.join("obj/a.o")).unwrap(), obj);
    let stats = ActionCache::stats(&checkout.repo.db).unwrap();
    assert_eq!((stats.hits, stats.misses, stats.passthroughs), (1, 1, 0));

    // `-Wa,...` must stay in canonical_args (key) while staying out of preprocess_args (`-E -Werror`).
    let parsed = checkout.parse(&command("clang++", &["-Wa,--crel,--allow-experimental-crel", "-fno-tree-vectorize"])).unwrap();
    assert!(parsed.canonical_args.iter().any(|x| x == "-Wa,--crel,--allow-experimental-crel"));
    assert!(!parsed.preprocess_args.iter().any(|x| x.starts_with("-Wa,")));
    assert!(parsed.preprocess_args.iter().any(|x| x == "-fno-tree-vectorize"));

    // Unsafe or malformed `-Wa,...` assembler flags must still pass through fail-closed.
    for bad in ["-Wa,", "-Wa,--crel,", "-Wa,--gdwarf-5", "-Wa,--crel,-al=out.lst", "-Wa,-adhln"] {
        assert_eq!(
            checkout.parse(&command("clang++", &[bad])).err().as_deref(),
            Some(format!("unsupported flag {bad}").as_str()),
            "{bad}"
        );
    }

    if !system_clang() || !cfg!(target_os = "linux") {
        return;
    }
    std::fs::write(checkout.root.join("src/a.cc"), "extern int ext_fn(int);\nint crel_sum(int x) { return ext_fn(x) + 1; }\n")
        .unwrap();
    let plain = command("clang++", &["-O2", "-Werror", "-fno-tree-vectorize"]);
    let crel = command("clang++", &["-O2", "-Werror", "-fno-tree-vectorize", "-Wa,--crel,--allow-experimental-crel"]);
    let compile_read = |cmd: &[String], want: &'static str| {
        assert_eq!(checkout.build(&a, cmd), Ok(want));
        let bytes = std::fs::read(a.join("obj/a.o")).unwrap();
        std::fs::remove_file(a.join("obj/a.o")).unwrap();
        bytes
    };
    let plain_obj = compile_read(&plain, "miss");
    assert_eq!(compile_read(&plain, "hit"), plain_obj);
    // Supported older toolchains (e.g. Clang 18) predate LLVM CREL; probe exact flags before asserting CREL objects.
    let crel_supported = Command::new(&crel[0]).current_dir(&a).args(&crel[1..]).output().is_ok_and(|o| o.status.success());
    let _ = std::fs::remove_file(a.join("obj/a.o"));
    let _ = std::fs::remove_file(a.join("obj/a.o.d"));
    if !crel_supported {
        return;
    }
    let crel_obj = compile_read(&crel, "miss");
    assert_ne!(plain_obj, crel_obj, "CREL object must differ from plain ELF object");
    assert_eq!(compile_read(&crel, "hit"), crel_obj);
}

#[test]
fn universal_section_addrsig_gcc_toolchain_and_declared_clang_plugins_cache_soundly() {
    let checkout = Checkout::new("universal-plugins");
    let compiler = stub_compiler(&checkout.root);
    let a = checkout.out("A");
    let rules = checkout.root.join("build/config/rules.txt");
    let cfg = checkout.root.join("build/config/plugin_cfg.yaml");
    std::fs::write(&rules, "+src/\n-vendor/\n").unwrap();
    std::fs::write(&cfg, "strict: true\n").unwrap();

    // Without layr.toml declaration, any -Xclang -add-plugin fails closed.
    let plugin_flags = [
        "-fno-unique-section-names",
        "-faddrsig",
        "--gcc-toolchain=/opt/sdk/toolchain",
        "-Xclang",
        "-add-plugin",
        "-Xclang",
        "my-check",
        "-Xclang",
        "-plugin-arg-my-check",
        "-Xclang",
        "strict-mode",
        "-Xclang",
        "-plugin-arg-my-check",
        "-Xclang",
        "exclude-dir=../../vendor/",
        "-Xclang",
        "-plugin-arg-my-check",
        "-Xclang",
        "config=../../build/config/plugin_cfg.yaml",
        "-Xclang",
        "-add-plugin",
        "-Xclang",
        "path-audit",
        "-Xclang",
        "-plugin-arg-path-audit",
        "-Xclang",
        "../../build/config/rules.txt",
    ];
    assert!(checkout.parse(&command("clang++", &plugin_flags)).is_err());

    // Declare plugins generically via layr.toml: tracked line config + project-local config both work.
    std::fs::write(checkout.root.join("layr.toml"), "[action_cache]\nclang_plugins = [\"my-check\"]\n").unwrap();
    std::fs::write(checkout.repo.project_dir.join("layr.toml"), "[action_cache]\nclang_plugins = [\"path-audit\"]\n").unwrap();

    let args = command(&compiler, &plugin_flags);
    assert_eq!(checkout.build(&a, &args), Ok("miss"));
    let obj = std::fs::read(a.join("obj/a.o")).unwrap();
    std::fs::remove_file(a.join("obj/a.o")).unwrap();
    assert_eq!(checkout.build(&a, &args), Ok("hit"));
    assert_eq!(std::fs::read(a.join("obj/a.o")).unwrap(), obj);

    // Editing, creating, or deleting any file-valued plugin argument invalidates immediately.
    std::fs::write(&rules, "+src/\n+lib/\n").unwrap();
    assert_eq!(checkout.build(&a, &args), Ok("miss"));
    assert_eq!(checkout.build(&a, &args), Ok("hit"));
    std::fs::write(&cfg, "strict: false\n").unwrap();
    assert_eq!(checkout.build(&a, &args), Ok("miss"));
    std::fs::remove_file(&cfg).unwrap();
    assert_eq!(checkout.build(&a, &args), Ok("miss"));
    std::fs::write(&cfg, "strict: true\n").unwrap();

    // Plugin flags stay out of both preprocess_args and canonical_args, while --gcc-toolchain reaches -E
    // and disables direct mode so newer sibling GCC installations cannot cause stale direct hits.
    let parsed = checkout.parse(&command("clang++", &plugin_flags)).unwrap();
    assert!(!parsed.direct_allowed);
    assert!(parsed.preprocess_args.iter().any(|x| x == "--gcc-toolchain=/opt/sdk/toolchain"));
    assert!(!parsed.preprocess_args.iter().any(|x| x == "-add-plugin" || x.starts_with("-plugin-arg-")));
    assert!(!parsed.canonical_args.iter().any(|x| x == "my-check" || x == "-add-plugin" || x.starts_with("-plugin-arg-")));
    assert!(parsed.plugin_args.iter().any(|(f, v, _)| f == "-add-plugin" && v == "my-check"));
    assert!(parsed.plugin_args.iter().any(|(_, v, files)| v == "../../build/config/rules.txt" && files.len() == 1));
    assert!(parsed.plugin_args.iter().any(|(_, v, files)| v == "config=../../build/config/plugin_cfg.yaml" && files.len() == 1));
    assert!(parsed.plugin_args.iter().any(|(_, v, files)| v == "exclude-dir=../../vendor/" && files.is_empty()));

    // Opposite toggles, toolchain paths, and plugin declarations produce distinct keys.
    let ctx = ActionExecCtx { cwd: a.clone(), ..ActionExecCtx::from_current_process() };
    let src = blake3::hash(b"");
    let key = |f: &[&str]| {
        let p = checkout.parse(&command("clang++", f)).unwrap_or_else(|e| panic!("{f:?}: {e}"));
        compute_direct_key("clang++\0stub", &p, &src, &ctx)
    };
    assert_ne!(key(&["-fno-unique-section-names"]), key(&["-funique-section-names"]));
    assert_ne!(key(&["-faddrsig"]), key(&["-fno-addrsig"]));
    assert_ne!(key(&["--gcc-toolchain=/sdk/a"]), key(&["--gcc-toolchain=/sdk/b"]));
    assert_ne!(
        key(&["-Xclang", "-add-plugin", "-Xclang", "my-check"]),
        key(&["-Xclang", "-add-plugin", "-Xclang", "path-audit"]),
    );

    // Finding 4: exact literal preserved (two empty files never collide; literal blake3:<hex> never collides),
    // filenames containing '=' are hashed, and directories / mode-000 parents / empty plugin names fail closed.
    let strict = a.join("strict");
    let relaxed = a.join("relaxed");
    let eq_file = a.join("rules=2026");
    let rules_dir = a.join("rules_dir");
    let hidden_dir = a.join("hidden");
    std::fs::write(&strict, "").unwrap();
    std::fs::write(&relaxed, "").unwrap();
    std::fs::write(&eq_file, "v1\n").unwrap();
    std::fs::create_dir_all(&rules_dir).unwrap();
    std::fs::write(rules_dir.join("child.txt"), "x").unwrap();
    std::fs::create_dir_all(&hidden_dir).unwrap();
    std::fs::write(hidden_dir.join("rules"), "secret").unwrap();
    let empty_digest = format!("blake3:{}", blake3::hash(b"").to_hex());
    assert_ne!(
        key(&["-Xclang", "-plugin-arg-my-check", "-Xclang", "strict"]),
        key(&["-Xclang", "-plugin-arg-my-check", "-Xclang", "relaxed"]),
    );
    assert_ne!(
        key(&["-Xclang", "-plugin-arg-my-check", "-Xclang", "config=strict"]),
        key(&["-Xclang", "-plugin-arg-my-check", "-Xclang", "config=relaxed"]),
    );
    assert_ne!(
        key(&["-Xclang", "-plugin-arg-my-check", "-Xclang", "strict"]),
        key(&["-Xclang", "-plugin-arg-my-check", "-Xclang", &empty_digest]),
    );
    let eq_k1 = key(&["-Xclang", "-plugin-arg-my-check", "-Xclang", "rules=2026"]);
    std::fs::write(&eq_file, "v2\n").unwrap();
    let eq_k2 = key(&["-Xclang", "-plugin-arg-my-check", "-Xclang", "rules=2026"]);
    assert_ne!(eq_k1, eq_k2, "editing file literally named 'rules=2026' must invalidate key");

    // Existing directory must bypass caching.
    assert!(checkout.parse(&command("clang++", &["-Xclang", "-plugin-arg-my-check", "-Xclang", "rules_dir"])).is_err());
    assert!(checkout.parse(&command("clang++", &["-Xclang", "-plugin-arg-my-check", "-Xclang", "dir=rules_dir"])).is_err());

    // Mode-000 parent directory must bypass caching (not silently treat as absent).
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&hidden_dir, std::fs::Permissions::from_mode(0o000)).unwrap();
    let hidden_res = checkout.parse(&command("clang++", &["-Xclang", "-plugin-arg-my-check", "-Xclang", "hidden/rules"]));
    std::fs::set_permissions(&hidden_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(hidden_res.is_err(), "mode-000 parent dir must fail closed");

    // Empty plugin names in layr.toml must be ignored so -plugin-arg- cannot be accepted.
    std::fs::write(checkout.root.join("layr.toml"), "[action_cache]\nclang_plugins = [\"\", \"my-check\"]\n").unwrap();
    assert!(checkout.parse(&command("clang++", &["-Xclang", "-plugin-arg-", "-Xclang", "x"])).is_err());
    assert!(checkout.parse(&command("clang++", &["-Xclang", "-add-plugin", "-Xclang", ""])).is_err());

    // Undeclared plugins, dynamic -load, missing -Xclang wrapper, non-clang drivers, separate --gcc-toolchain, and empty --gcc-toolchain= fail closed.
    for bad in [
        &["--gcc-toolchain="][..],
        &["--gcc-toolchain", "/sdk/a"],
        &["-Xclang", "-load", "-Xclang", "libplugin.so"],
        &["-Xclang", "-add-plugin", "-Xclang", "undeclared"],
        &["-Xclang", "-add-plugin", "my-check"],
        &["-Xclang", "-plugin-arg-undeclared", "-Xclang", "foo"],
    ] {
        assert!(checkout.parse(&command("clang++", bad)).is_err(), "expected passthrough for {bad:?}");
    }
    assert!(checkout.parse(&command("g++", &["-Xclang", "-add-plugin", "-Xclang", "my-check"])).is_err());

    // Rule-dependent shim: editing a plugin rule file changes compiler exit code / object bytes.
    let shim = checkout.root.join("rule-shim-dir/clang++");
    std::fs::create_dir_all(shim.parent().unwrap()).unwrap();
    std::fs::write(
        &shim,
        r#"#!/bin/sh
mode=; out=; mf=; src=; prev=; rule=
for a in "$@"; do
  case "$prev" in
    -o) out=$a; prev=; continue ;;
    -MF) mf=$a; prev=; continue ;;
    -MQ|-MT) prev=; continue ;;
    -Xclang) case "$a" in rule=*) rule=${a#rule=} ;; esac; prev=; continue ;;
  esac
  case "$a" in
    --version) echo "rule-shim clang 1.0"; exit 0 ;;
    -E) mode=E ;; -c) mode=C ;;
    -o|-MF|-MQ|-MT|-Xclang) prev=$a ;;
    -*) ;;
    *) src=$a ;;
  esac
done
if [ "$mode" = E ]; then
  [ -n "$mf" ] && printf '%s: %s\n' "${out:-a.o}" "$src" > "$mf"
  cat "$src"
elif [ "$mode" = C ]; then
  content=$(cat "$rule")
  [ "$content" = "deny" ] && exit 1
  [ -n "$mf" ] && printf '%s: %s\n' "${out:-a.o}" "$src" > "$mf"
  printf 'OBJ:%s\n' "$content" > "$out"
fi
"#,
    )
    .unwrap();
    std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();
    let rule_file = a.join("shim.rules");
    std::fs::write(&rule_file, "allow-v1").unwrap();
    let shim_args = command(shim.to_str().unwrap(), &["-Xclang", "-plugin-arg-my-check", "-Xclang", "rule=shim.rules"]);
    assert_eq!(checkout.build(&a, &shim_args), Ok("miss"));
    assert_eq!(std::fs::read_to_string(a.join("obj/a.o")).unwrap(), "OBJ:allow-v1\n");
    assert_eq!(checkout.build(&a, &shim_args), Ok("hit"));
    std::fs::write(&rule_file, "allow-v2").unwrap();
    assert_eq!(checkout.build(&a, &shim_args), Ok("miss"));
    assert_eq!(std::fs::read_to_string(a.join("obj/a.o")).unwrap(), "OBJ:allow-v2\n");

    // Finding 1 (TOCTOU): mutating a plugin rule between lookup and store must skip caching
    // so a failing rule ("deny") can never permanently cache a succeeding object.
    std::fs::write(&rule_file, "deny").unwrap();
    let miss_ctx = ActionExecCtx { cwd: a.clone(), ..ActionExecCtx::from_current_process() };
    let miss = match ActionCache::lookup_in_ctx(&checkout.repo.pool, &checkout.repo.db, &shim_args, &miss_ctx, None).unwrap() {
        ActionLookupOutcome::Miss(m) => m,
        other => panic!("expected miss for deny rule, got {other:?}"),
    };
    std::fs::write(&rule_file, "allow-race").unwrap();
    compile(&a, &shim_args);
    assert!(
        ActionCache::store_prepared(&checkout.repo.pool, &checkout.repo.db, &miss).unwrap().is_none(),
        "changed plugin rule must prevent storing prepared miss"
    );
    std::fs::write(&rule_file, "deny").unwrap();
    let _ = std::fs::remove_file(a.join("obj/a.o"));
    assert!(
        matches!(
            ActionCache::lookup_in_ctx(&checkout.repo.pool, &checkout.repo.db, &shim_args, &miss_ctx, None).unwrap(),
            ActionLookupOutcome::Miss(_)
        ),
        "direct lookup must miss when race was rejected"
    );
    let pp_ctx = ActionExecCtx { disable_direct: true, ..miss_ctx.clone() };
    assert!(
        matches!(
            ActionCache::lookup_in_ctx(&checkout.repo.pool, &checkout.repo.db, &shim_args, &pp_ctx, None).unwrap(),
            ActionLookupOutcome::Miss(_)
        ),
        "preprocessed lookup must miss when race was rejected"
    );

    // Also catch absence followed by creation between lookup and store.
    let late_rule = a.join("late.rules");
    let _ = std::fs::remove_file(&late_rule);
    let late_args = command(shim.to_str().unwrap(), &["-Xclang", "-plugin-arg-my-check", "-Xclang", "rule=late.rules"]);
    let late_miss = match ActionCache::lookup_in_ctx(&checkout.repo.pool, &checkout.repo.db, &late_args, &miss_ctx, None).unwrap()
    {
        ActionLookupOutcome::Miss(m) => m,
        other => panic!("expected miss for absent late rule, got {other:?}"),
    };
    std::fs::write(&late_rule, "allow-late").unwrap();
    compile(&a, &late_args);
    assert!(
        ActionCache::store_prepared(&checkout.repo.pool, &checkout.repo.db, &late_miss).unwrap().is_none(),
        "creating a previously absent plugin candidate must prevent storing prepared miss"
    );

    // Serialized PreparedCompileMiss stays linear in plugin argument length even with hundreds of '=' signs
    // (kept under macOS PATH_MAX=1024 even under long TMPDIRs).
    let many_eq = format!("{}end", format!("{}x/", "=".repeat(240)).repeat(2));
    let many_eq_args = command(shim.to_str().unwrap(), &["-Xclang", "-plugin-arg-my-check", "-Xclang", &many_eq]);
    let many_eq_miss =
        match ActionCache::lookup_in_ctx(&checkout.repo.pool, &checkout.repo.db, &many_eq_args, &miss_ctx, None).unwrap() {
            ActionLookupOutcome::Miss(m) => m,
            other => panic!("expected miss for many-equals plugin arg, got {other:?}"),
        };
    let encoded_len = serde_json::to_vec(&many_eq_miss).unwrap().len();
    assert!(
        encoded_len < many_eq.len() * 2 + 4096,
        "PreparedCompileMiss blew up to {encoded_len} bytes for {}-byte arg",
        many_eq.len()
    );

    // Finding 3: pre-existing oversized last_remote_error in stats JSON is normalized on next counter write.
    let stats_path = checkout.repo.db.path().with_file_name(STATS_FILE_NAME);
    let huge = "E".repeat(16_384);
    std::fs::write(
        &stats_path,
        serde_json::to_vec(&PersistedCounters {
            remote_errors: 1,
            last_remote_error: Some(huge),
            ..PersistedCounters::default()
        })
        .unwrap(),
    )
    .unwrap();
    bump_counter(&checkout.repo.db, CounterKind::Hit { direct: false, remote: None }).unwrap();
    let raw_after = std::fs::read_to_string(&stats_path).unwrap();
    assert!(raw_after.len() < 1024, "oversized last_remote_error must be truncated on write, got {} bytes", raw_after.len());
    let persisted: PersistedCounters = serde_json::from_str(&raw_after).unwrap();
    assert!(persisted.last_remote_error.as_deref().unwrap().len() <= MAX_REMOTE_ERROR_BYTES);

    if !system_clang() || !cfg!(target_os = "linux") {
        return;
    }
    std::fs::write(checkout.root.join("src/a.cc"), "int sec_a() { return 1; }\nint sec_b() { return 2; }\n").unwrap();
    let unique = command("clang++", &["-O2", "-ffunction-sections", "-funique-section-names", "-fno-addrsig"]);
    let non_unique = command("clang++", &["-O2", "-ffunction-sections", "-fno-unique-section-names", "-faddrsig"]);
    let compile_read = |cmd: &[String], want: &'static str| {
        assert_eq!(checkout.build(&a, cmd), Ok(want));
        let bytes = std::fs::read(a.join("obj/a.o")).unwrap();
        std::fs::remove_file(a.join("obj/a.o")).unwrap();
        bytes
    };
    let (u_obj, nu_obj) = (compile_read(&unique, "miss"), compile_read(&non_unique, "miss"));
    assert_ne!(u_obj, nu_obj);
    assert_eq!((compile_read(&unique, "hit"), compile_read(&non_unique, "hit")), (u_obj, nu_obj));
}

// Regression tests with real Clang for Findings 1, 2, 3 from Slice 5 adversarial review.
#[test]
fn real_clang_gcc_toolchain_and_plugin_payload_isolation() {
    if !system_clang() || !cfg!(target_os = "linux") {
        return;
    }
    let checkout = Checkout::new("clang-s5-regressions");
    std::fs::write(checkout.root.join("layr.toml"), "[action_cache]\nclang_plugins = [\"audit\"]\n").unwrap();
    let a = checkout.out("A");

    // Finding 1: adding a newer GCC installation under --gcc-toolchain= must not return stale direct hits.
    let triple = if cfg!(target_arch = "aarch64") { "aarch64-linux-gnu" } else { "x86_64-pc-linux-gnu" };
    std::fs::create_dir_all(a.join(format!("sdk/lib/gcc/{triple}/13"))).unwrap();
    std::fs::write(a.join(format!("sdk/lib/gcc/{triple}/13/crtbegin.o")), []).unwrap();
    std::fs::create_dir_all(a.join("sdk/include/c++/13")).unwrap();
    std::fs::write(a.join("sdk/include/c++/13/num.h"), "#define NUM 13\n").unwrap();
    std::fs::write(a.join("tc.cc"), "#include <num.h>\nint num = NUM;\n").unwrap();
    let tc_args: Vec<String> =
        ["clang++", "--gcc-toolchain=sdk", "-c", "tc.cc", "-o", "tc.o"].into_iter().map(String::from).collect();
    ActionCache::zero_stats(&checkout.repo.db).unwrap();
    assert_eq!(checkout.build(&a, &tc_args), Ok("miss"));
    let obj13 = std::fs::read(a.join("tc.o")).unwrap();
    assert_eq!(checkout.build(&a, &tc_args), Ok("hit"));
    let st = ActionCache::stats(&checkout.repo.db).unwrap();
    assert_eq!((st.hits, st.direct_hits), (1, 0), "--gcc-toolchain= must use preprocessed hits, not direct mode");
    std::fs::create_dir_all(a.join(format!("sdk/lib/gcc/{triple}/14"))).unwrap();
    std::fs::write(a.join(format!("sdk/lib/gcc/{triple}/14/crtbegin.o")), []).unwrap();
    std::fs::create_dir_all(a.join("sdk/include/c++/14")).unwrap();
    std::fs::write(a.join("sdk/include/c++/14/num.h"), "#define NUM 14\n").unwrap();
    assert_eq!(checkout.build(&a, &tc_args), Ok("miss"), "newer GCC version under --gcc-toolchain= must invalidate");
    let obj14 = std::fs::read(a.join("tc.o")).unwrap();
    assert_ne!(obj13, obj14, "recompiled object must reflect GCC 14 header");

    // Finding 2: plugin payload `-I` must not consume the following `-Ifirst` include dir.
    std::fs::create_dir_all(a.join("first")).unwrap();
    std::fs::create_dir_all(a.join("second")).unwrap();
    std::fs::write(a.join("second/n.h"), "#define K 2\n").unwrap();
    std::fs::write(a.join("inc.cc"), "#include <n.h>\nint k = K;\n").unwrap();
    let inc_args: Vec<String> =
        ["clang++", "-c", "inc.cc", "-o", "inc.o", "-Xclang", "-plugin-arg-audit", "-Xclang", "-I", "-Ifirst", "-Isecond"]
            .into_iter()
            .map(String::from)
            .collect();
    assert_eq!(checkout.build(&a, &inc_args), Ok("miss"));
    let obj_k2 = std::fs::read(a.join("inc.o")).unwrap();
    assert_eq!(checkout.build(&a, &inc_args), Ok("hit"));
    std::fs::write(a.join("first/n.h"), "#define K 1\n").unwrap();
    assert_eq!(checkout.build(&a, &inc_args), Ok("miss"), "shadowing header in -Ifirst must invalidate direct hit");
    let obj_k1 = std::fs::read(a.join("inc.o")).unwrap();
    assert_ne!(obj_k2, obj_k1);

    // Finding 3: plugin payload `-gno-record-command-line` must not disable `-grecord-command-line`.
    std::fs::write(a.join("rec.cc"), "int x = 1;\n").unwrap();
    let rec1: Vec<String> = [
        "clang++",
        "-g",
        "-grecord-command-line",
        "-c",
        "rec.cc",
        "-o",
        "first.o",
        "-Xclang",
        "-plugin-arg-audit",
        "-Xclang",
        "-gno-record-command-line",
    ]
    .into_iter()
    .map(String::from)
    .collect();
    let rec2: Vec<String> = [
        "clang++",
        "-g",
        "-grecord-command-line",
        "-c",
        "rec.cc",
        "-o",
        "second.o",
        "-Xclang",
        "-plugin-arg-audit",
        "-Xclang",
        "-gno-record-command-line",
    ]
    .into_iter()
    .map(String::from)
    .collect();
    assert_eq!(checkout.build(&a, &rec1), Ok("miss"));
    assert_eq!(checkout.build(&a, &rec2), Ok("miss"), "changing -o with -grecord-command-line must miss despite plugin payload");
    assert_ne!(std::fs::read(a.join("first.o")).unwrap(), std::fs::read(a.join("second.o")).unwrap());
}

#[test]
fn m160_flags_are_accepted_and_malformed_variants_rejected() {
    let checkout = Checkout::new("m160-flags");
    let valid_single: &[&str] = &[
        "-fmodule-local-hints",
        "-fno-module-local-hints",
        "-fsized-deallocation",
        "-fno-sized-deallocation",
        "-falign-functions",
        "-fno-align-functions",
        "-fobjc-exceptions",
        "-fno-objc-exceptions",
        "-fshort-enums",
        "-fno-short-enums",
        "-fparse-all-comments",
        "-fno-parse-all-comments",
        "-fexperimental-relative-c++-abi-vtables",
        "-fno-experimental-relative-c++-abi-vtables",
        "-mavx512f",
        "-mno-avx512f",
        "-mavx512bw",
        "-mavx512cd",
        "-mavx512dq",
        "-mavx512vl",
        "-mavx512vnni",
        "-mavx512vbmi",
        "-mavx512fp16",
        "-mavx512bf16",
        "-mavxvnni",
        "-mavxvnniint8",
        "-mgfni",
        "-mamx-int8",
        "-mamx-tile",
        "-mamx-fp16",
        "-mno-amx-fp16",
        "-fsanitize=alloc-token",
        "-fsanitize=array-bounds,alloc-token",
        "-fsanitize-trap=alloc-token",
        "-fsanitize-ignore-for-ubsan-feature=alloc-token",
        "-fno-sanitize=function",
        "-fno-sanitize=alloc-token",
        "-fno-sanitize=array-bounds,function",
        "-fvisibility-global-new-delete=default",
        "-fvisibility-global-new-delete=protected",
        "-fvisibility-global-new-delete=hidden",
        "-fvisibility-global-new-delete=force-hidden",
        "-ferror-limit=19",
        "-mbranch-protection=none",
        "-mbranch-protection=standard",
        "-mbranch-protection=bti+pac-ret+leaf+b-key+pc+gcs",
        "-mprefer-vector-width=256",
        "-mprefer-vector-width=none",
        "-mcmodel=tiny",
        "-mcmodel=small",
        "-mcmodel=kernel",
        "-mcmodel=medium",
        "-mcmodel=large",
        "--system-header-prefix=v8",
        "--no-system-header-prefix=cppgc/",
        "-miphoneos-version-min=16.0",
        "-mios-version-min=17.4",
        "-mios-simulator-version-min=18.0",
        "-mtargetos=ios26.0-simulator",
        "-Xclang=-sys-header-deps",
        "-Xclang=-fno-cxx-modules",
        "-Xclang=-fno-lifetime-safety-inference",
        "-Xclang=-falloc-token-mode=typefunchashpointersplit",
        "-Wa,-fdebug-compilation-dir,.",
        "-Wa,--crel,-fdebug-compilation-dir,../src",
        "-ObjC",
        "-ObjC++",
        "-gsimple-template-names",
        "-gno-simple-template-names",
        "-gsimple-template-names=simple",
        "-gsimple-template-names=mangled",
        "-mmark-bti-property",
    ];
    for flag in valid_single {
        let parsed = checkout.parse(&command("clang++", &[flag])).unwrap_or_else(|e| panic!("{flag}: {e}"));
        assert!(parsed.canonical_args.iter().any(|a| a == flag), "missing {flag} in canonical_args");
    }

    // Multi-token M160 flags: -Xclang pairs and -mllvm
    let multi_cases: &[&[&str]] = &[
        &["-Xclang", "-fno-cxx-modules"],
        &["-Xclang", "-fno-lifetime-safety-inference"],
        &["-Xclang", "-falloc-token-mode=typefunchashpointersplit"],
        &["-Xclang", "-target-feature", "-Xclang", "+aes"],
        &["-Xclang", "-target-feature", "-Xclang", "-sse4.2"],
        &["-Xclang=-target-feature", "-Xclang=+crc"],
        &["-mllvm", "-machine-outliner-reruns=2"],
    ];
    for flags in multi_cases {
        let parsed = checkout.parse(&command("clang++", flags)).unwrap_or_else(|e| panic!("{flags:?}: {e}"));
        for tok in *flags {
            assert!(parsed.canonical_args.iter().any(|a| a == tok), "{flags:?}: missing {tok} in canonical_args");
            assert!(parsed.preprocess_args.iter().any(|a| a == tok), "{flags:?}: missing {tok} in preprocess_args");
        }
    }

    // -Wa,-fdebug-compilation-dir,<dir> is kept in canonical_args, but does NOT suppress cwd for
    // C/C++ or ThinLTO IR because Clang appends -fdebug-compilation-dir=<cwd> after it in -cc1.
    let wa_plain = checkout.parse(&command("clang++", &["-Wa,--crel"])).unwrap();
    assert!(!wa_plain.explicit_compilation_dir);
    let wa_dir = checkout.parse(&command("clang++", &["-Wa,-fdebug-compilation-dir,."])).unwrap();
    assert!(!wa_dir.explicit_compilation_dir);
    assert!(!wa_dir.preprocess_args.iter().any(|a| a.starts_with("-Wa,")));

    // -Xclang -sys-header-deps and -Xclang=-sys-header-deps set has_sys_header_deps
    assert!(checkout.parse(&command("clang++", &["-Xclang", "-sys-header-deps"])).unwrap().has_sys_header_deps);
    assert!(checkout.parse(&command("clang++", &["-Xclang=-sys-header-deps"])).unwrap().has_sys_header_deps);

    // -ObjC and -ObjC++ are Clang-only (kept in both canonical_args and preprocess_args, rejected on g++).
    for flag in ["-ObjC", "-ObjC++"] {
        let parsed = checkout.parse(&command("clang++", &[flag])).unwrap();
        assert!(parsed.canonical_args.iter().any(|a| a == flag));
        assert!(parsed.preprocess_args.iter().any(|a| a == flag));
        assert_eq!(checkout.parse(&command("g++", &[flag])).err().as_deref(), Some(format!("unsupported flag {flag}").as_str()),);
    }

    // Malformed / unsafe variants must fail closed
    let invalid: &[&[&str]] = &[
        &["-gsimple-template-names=bogus"],
        &["-fsanitize=function"],
        &["-fno-sanitize=address"],
        &["-fvisibility-global-new-delete=bogus"],
        &["-ferror-limit="],
        &["-ferror-limit=10a"],
        &["-mbranch-protection="],
        &["-mbranch-protection=bti+"],
        &["-mbranch-protection=bti+bogus"],
        &["-mprefer-vector-width=abc"],
        &["-mcmodel=huge"],
        &["--system-header-prefix="],
        &["--no-system-header-prefix="],
        &["-mios-version-min=16.0;bad"],
        &["-mtargetos="],
        &["-mtargetos=ios;bad"],
        &["-Xclang="],
        &["-Xclang=-falloc-token-mode="],
        &["-Xclang=-falloc-token-mode=bad-mode"],
        &["-Xclang", "-target-feature"],
        &["-Xclang", "-target-feature", "+aes"],
        &["-Xclang", "-target-feature", "-Xclang", "aes"],
        &["-Xclang", "-target-feature", "-Xclang", "+"],
        &["-mllvm", "-machine-outliner-reruns="],
        &["-mllvm", "-machine-outliner-reruns=abc"],
        &["-Wa,-fdebug-compilation-dir"],
        &["-Wa,-fdebug-compilation-dir,"],
        &["-Wa,-fdebug-compilation-dir,.,--bogus"],
    ];
    for flags in invalid {
        assert!(checkout.parse(&command("clang++", flags)).is_err(), "expected rejection for {flags:?}");
    }
}

#[test]
fn clang_keys_ignore_path_while_gcc_keeps_path() {
    let checkout = Checkout::new("path-free");
    let a = checkout.out("A");
    let base_ctx = ActionExecCtx { cwd: a.clone(), ..ActionExecCtx::from_current_process() };
    let mut ctx1 = base_ctx.clone();
    let mut ctx2 = base_ctx.clone();
    let orig_path = base_ctx.env.get("PATH").cloned().unwrap_or_else(|| "/usr/bin:/bin".into());
    ctx1.env.insert("PATH".into(), format!("/nonexistent/alpha:{orig_path}"));
    ctx2.env.insert("PATH".into(), format!("/nonexistent/beta:{orig_path}:/extra/gamma"));

    // GCC keeps PATH in the key; Clang excludes PATH from the key.
    let src_hash = blake3::hash(b"int x = 1;\n");
    let gcc_parsed = checkout.parse(&command("g++", &[])).unwrap();
    assert_ne!(
        compute_direct_key("g++\0stub", &gcc_parsed, &src_hash, &ctx1),
        compute_direct_key("g++\0stub", &gcc_parsed, &src_hash, &ctx2),
        "g++ must keep PATH in compile_key",
    );
    let clang_parsed = checkout.parse(&command("clang++", &[])).unwrap();
    assert_eq!(
        compute_direct_key("clang++\0stub", &clang_parsed, &src_hash, &ctx1),
        compute_direct_key("clang++\0stub", &clang_parsed, &src_hash, &ctx2),
        "clang++ must exclude PATH from compile_key",
    );
    // Other codegen env vars like CPATH still affect clang++ keys.
    let mut ctx3 = ctx1.clone();
    ctx3.env.insert("CPATH".into(), "/some/include/dir".into());
    assert_ne!(
        compute_direct_key("clang++\0stub", &clang_parsed, &src_hash, &ctx1),
        compute_direct_key("clang++\0stub", &clang_parsed, &src_hash, &ctx3),
    );

    if !system_clang() {
        return;
    }
    let args = command("clang++", &["-O2", "-c"]);
    let args: Vec<String> = args.into_iter().filter(|a| a != "-c").chain(["-c".into()]).collect();
    // Build #1 with PATH #1 -> miss
    ActionCache::zero_stats(&checkout.repo.db).unwrap();
    match ActionCache::lookup_in_ctx(&checkout.repo.pool, &checkout.repo.db, &args, &ctx1, None).unwrap() {
        ActionLookupOutcome::Miss(miss) => {
            compile(&a, &args);
            assert!(ActionCache::store_prepared(&checkout.repo.pool, &checkout.repo.db, &miss).unwrap().is_some());
        }
        other => panic!("expected miss, got {other:?}"),
    }
    let obj1 = std::fs::read(a.join("obj/a.o")).unwrap();
    std::fs::remove_file(a.join("obj/a.o")).unwrap();

    // Build #2 with completely different PATH #2 -> Direct Mode hit!
    match ActionCache::lookup_in_ctx(&checkout.repo.pool, &checkout.repo.db, &args, &ctx2, None).unwrap() {
        ActionLookupOutcome::Hit { .. } => {}
        other => panic!("expected direct hit across PATH change, got {other:?}"),
    }
    assert_eq!(std::fs::read(a.join("obj/a.o")).unwrap(), obj1);
    let st_direct = ActionCache::stats(&checkout.repo.db).unwrap();
    assert_eq!(st_direct.direct_hits, 1);
    std::fs::remove_file(a.join("obj/a.o")).unwrap();

    // Build #3 with PATH #2 and disable_direct=true -> Preprocessed hit!
    let pp_ctx2 = ActionExecCtx { disable_direct: true, ..ctx2 };
    match ActionCache::lookup_in_ctx(&checkout.repo.pool, &checkout.repo.db, &args, &pp_ctx2, None).unwrap() {
        ActionLookupOutcome::Hit { .. } => {}
        other => panic!("expected preprocessed hit across PATH change, got {other:?}"),
    }
    assert_eq!(std::fs::read(a.join("obj/a.o")).unwrap(), obj1);
    let st_pp = ActionCache::stats(&checkout.repo.db).unwrap();
    assert_eq!(st_pp.hits, 2);
    assert_eq!(st_pp.direct_hits, 1);
}

#[test]
fn sys_header_deps_uses_single_pass_preprocessor_with_identical_deps() {
    if !system_clang() {
        return;
    }
    let checkout = Checkout::new("sys-header-deps");
    std::fs::write(checkout.root.join("src/a.cc"), "#include <stddef.h>\n#include \"a.h\"\nsize_t v() { return VALUE; }\n")
        .unwrap();
    let a = checkout.out("A");
    let ctx = ActionExecCtx { cwd: a.clone(), ..ActionExecCtx::from_current_process() };

    for flags in [&["-Xclang", "-sys-header-deps"][..], &["-Xclang=-sys-header-deps"][..]] {
        let args = command("clang++", flags);
        let parsed = checkout.parse(&args).unwrap();
        assert!(parsed.has_sys_header_deps);
        let pp_single = run_preprocessor("clang++", &parsed, &ctx, false, true).expect("single-pass preprocess");
        let (_, m_depfile) = preprocess("clang++", &parsed, &ctx, "-M", false, false, true).expect("-E -M preprocess");
        let m_deps = parse_makefile_deps(&m_depfile);
        assert_eq!(pp_single.dependencies, m_deps, "single-pass -MMD -Xclang -sys-header-deps must match -E -M");
        assert!(pp_single.dependencies.len() >= 3, "expected source + local + system headers, got {:?}", pp_single.dependencies);
    }

    // Prove via a counting wrapper around clang++ that only ONE -E invocation occurs.
    use std::os::unix::fs::PermissionsExt;
    let count_file = checkout.root.join("e_count.txt");
    let wrapper = checkout.root.join("clang++");
    std::fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\nfor a in \"$@\"; do [ \"$a\" = \"-E\" ] && echo 1 >> \"{}\"; done\nexec clang++ \"$@\"\n",
            count_file.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
    let args = command(wrapper.to_str().unwrap(), &["-Xclang", "-sys-header-deps"]);
    let parsed = checkout.parse(&args).unwrap();
    let _ = run_preprocessor(wrapper.to_str().unwrap(), &parsed, &ctx, false, true).unwrap();
    let invocations = std::fs::read_to_string(&count_file).unwrap().lines().count();
    assert_eq!(invocations, 1, "expected single -E pass with -Xclang -sys-header-deps, got {invocations}");
}

#[test]
fn allow_flags_accepts_safe_custom_tokens_and_rejects_denied_hazards() {
    let checkout = Checkout::new("allow-flags");
    std::fs::write(
        checkout.root.join("layr.toml"),
        "[action_cache]\nallow_flags = [\"-fcustom-safe-opt\", \"-ftime-trace\", \"-ftime-report\", \"-fproc-stat-report\", \"-gsplit-dwarf\", \"-fprofile-generate\", \"-fthinlto-index=a.bc\", \"-Xclang\", \"-mllvm\"]\n",
    ).unwrap();
    let ok_cmd = command("clang++", &["-fcustom-safe-opt"]);
    let parsed = checkout.parse(&ok_cmd).expect("custom safe flag must be accepted");
    assert!(parsed.canonical_args.contains(&"-fcustom-safe-opt".to_string()));
    assert!(parsed.preprocess_args.contains(&"-fcustom-safe-opt".to_string()));

    // Every denied hazard flag must STILL pass through even when listed in `allow_flags`.
    for hazard in
        ["-ftime-trace", "-ftime-report", "-fproc-stat-report", "-gsplit-dwarf", "-fprofile-generate", "-fthinlto-index=a.bc"]
    {
        assert!(
            checkout.parse(&command("clang++", &[hazard])).is_err(),
            "denied hazard flag {hazard} must never be admitted by allow_flags"
        );
    }
}

#[test]
fn corpora_directories_are_all_cacheable() {
    let checkout = Checkout::new("corpora");
    let corpora_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/action_cache/corpora");
    let mut seen = 0usize;
    for entry in std::fs::read_dir(&corpora_dir).expect("read corpora dir") {
        let dir = entry.unwrap().path();
        if !dir.is_dir() {
            continue;
        }
        let args_path = dir.join("args.txt");
        let raw = std::fs::read_to_string(&args_path).unwrap_or_else(|e| panic!("read {}: {e}", args_path.display()));
        let args: Vec<String> =
            raw.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')).map(str::to_string).collect();
        checkout.parse_all(&args).unwrap_or_else(|errs| panic!("corpus {} failed: {errs:?}", dir.display()));
        seen += 1;
    }
    assert!(seen >= 2, "expected at least 2 corpora under {}", corpora_dir.display());
}

fn is_unsupported_by_host_clang(stderr: &str) -> bool {
    stderr.contains("unknown argument")
        || stderr.contains("Unknown command line argument")
        || stderr.contains("unsupported option")
        || stderr.contains("unsupported argument")
        || stderr.contains("invalid argument")
        || stderr.contains("not supported")
        || stderr.contains("only allowed with")
}

#[test]
fn thinlto_and_pgo_cold_opt_cache_real_clang_bitcode() {
    let checkout = Checkout::new("thinlto");
    let a = checkout.out("A");
    let b = checkout.out("B");
    let lto_flags: &[&str] =
        &["-O2", "-flto=thin", "-fsplit-lto-unit", "-fwhole-program-vtables", "-fvisibility=hidden", "-ffile-compilation-dir=."];
    let pgo_flags: &[&str] = &[
        "-O2",
        "-flto=thin",
        "-fsplit-lto-unit",
        "-fwhole-program-vtables",
        "-fvisibility=hidden",
        "-ffile-compilation-dir=.",
        "-mllvm",
        "-pgo-cold-func-opt=minsize",
    ];
    // Always verify parsing accepts the full Chromium ThinLTO + PGO cold-opt command and keys distinct values.
    let pgo_cmd = command("clang++", pgo_flags);
    let pgo_parsed = checkout.parse(&pgo_cmd).expect("ThinLTO + pgo-cold-func-opt must parse as cacheable");
    let optsize_parsed = checkout
        .parse(&command("clang++", &["-flto=thin", "-mllvm", "-pgo-cold-func-opt=optsize"]))
        .expect("pgo-cold-func-opt=optsize must parse as cacheable");
    let ctx = ActionExecCtx { cwd: a.clone(), ..ActionExecCtx::from_current_process() };
    let src = blake3::hash(b"");
    assert_ne!(
        compute_direct_key("clang++\0stub", &pgo_parsed, &src, &ctx),
        compute_direct_key("clang++\0stub", &optsize_parsed, &src, &ctx),
    );

    if !system_clang() {
        assert!(std::env::var_os("CI").is_none(), "clang must be installed in CI");
        return;
    }
    // `-mllvm -pgo-cold-func-opt=` requires LLVM 19+; probe on older host Clangs (e.g. Ubuntu 24.04 Clang 18, Apple Clang).
    let probe = Command::new(&pgo_cmd[0]).current_dir(&a).args(&pgo_cmd[1..]).output().unwrap();
    let _ = std::fs::remove_file(a.join("obj/a.o"));
    let _ = std::fs::remove_file(a.join("obj/a.o.d"));
    let args = if probe.status.success() {
        pgo_cmd
    } else {
        let stderr = String::from_utf8_lossy(&probe.stderr);
        assert!(is_unsupported_by_host_clang(&stderr), "unexpected ThinLTO/PGO compile error: {stderr}");
        command("clang++", lto_flags)
    };
    assert_eq!(checkout.build(&a, &args), Ok("miss"));
    let obj_a = std::fs::read(a.join("obj/a.o")).unwrap();
    assert_eq!(checkout.build(&b, &args), Ok("hit"));
    assert_eq!(std::fs::read(b.join("obj/a.o")).unwrap(), obj_a, "ThinLTO bitcode must replay identically across dirs");
}

#[test]
fn clang_triple_oracle_validates_flag_tables() {
    if !system_clang() {
        assert!(std::env::var_os("CI").is_none(), "clang must be installed in CI");
        return;
    }
    // Flags that target another OS/arch or are Clang-fork-only (explicitly listed, never silently skipped).
    const CROSS_OR_FORK_ONLY: &[&str] = &[
        "-mmark-bti-property",
        "-moutline",
        "-mno-outline",
        "-m32",
        "-fobjc-weak",
        "-fblocks",
        "-fobjc-arc",
        "-fobjc-arc-exceptions",
        "-fobjc-exceptions",
        "-ObjC",
        "-ObjC++",
        "-fmodule-local-hints",
        "-fexperimental-relative-c++-abi-vtables",
        "-fdiagnostics-show-inlining-chain",
        "-mmacos-version-min",
        "-mmacosx-version-min",
        "-miphoneos-version-min",
        "-mios-version-min",
        "-mios-simulator-version-min",
        "-mtargetos",
        "-mbranch-protection",
        "-fvisibility-global-new-delete",
        "-falloc-token-mode",
        "-fno-lifetime-safety-inference",
        // Prefix/search/macro flags whose syntax needs a path or macro payload, tested individually in flag_tests.
        "-D",
        "-U",
        "-I",
        "-F",
        "-iframework",
        "-isystem",
        "-iquote",
        "-idirafter",
        "-std=",
        "-stdlib=",
        "--target=",
        "--sysroot=",
        "-fvisibility=",
        "-fdebug-prefix-map=",
        "-ffile-prefix-map=",
        "-fmacro-prefix-map=",
        "-gdwarf-",
        "-nostdinc",
        "-nostdinc++",
        "-fsanitize-ignore-for-ubsan-feature",
        "-enable-ext-tsp-block-placement",
        "-split-threshold-for-reg-with-hint",
    ];
    // Flags that require `-flto=thin` + `-fvisibility=hidden` to be accepted by Clang.
    const NEEDS_LTO: &[&str] =
        &["-fsplit-lto-unit", "-fwhole-program-vtables", "-fforce-emit-vtables", "-fvirtual-function-elimination"];
    const SIDECAR_CC1_MARKERS: &[&str] = &[
        "-ftime-trace=",
        "-opt-record-file",
        "-stack-usage-file",
        "-split-dwarf-file",
        "-fprofile-instrument=",
        "-fcoverage-mapping",
    ];

    let skip_for_host = |name: &str| -> bool {
        if CROSS_OR_FORK_ONLY.contains(&name) {
            return true;
        }
        if cfg!(target_arch = "x86_64") && name == "-mcpu" {
            return true;
        }
        if cfg!(target_arch = "aarch64")
            && (name == "-m64"
                || name == "-march"
                || name == "-mcmodel"
                || name == "-mprefer-vector-width"
                || name.starts_with("-mmmx")
                || name.starts_with("-msse")
                || name.starts_with("-mssse")
                || name.starts_with("-mavx")
                || matches!(
                    name,
                    "-mfma"
                        | "-mf16c"
                        | "-mbmi"
                        | "-mbmi2"
                        | "-mpopcnt"
                        | "-maes"
                        | "-mpclmul"
                        | "-msha"
                        | "-mgfni"
                        | "-mamx-int8"
                        | "-mamx-tile"
                        | "-mamx-fp16"
                ))
        {
            return true;
        }
        false
    };
    let sample_for = |shape: flags::Shape, name: &str| -> Vec<String> {
        match shape {
            flags::Shape::Exact => vec![name.to_string()],
            flags::Shape::Toggle => vec![name.to_string()],
            flags::Shape::Prefix => vec![],
            flags::Shape::OneOf(vals) => vec![format!("{name}={}", vals[0])],
            flags::Shape::Each(_, sets) => vec![format!("{name}={}", sets[0][0])],
            flags::Shape::Eq(_) => match name {
                "-march" => vec![format!("{name}=x86-64")],
                "-mcpu" | "-mtune" => vec![format!("{name}=generic")],
                "-ferror-limit" | "-mprefer-vector-width" => vec![format!("{name}=128")],
                "-machine-outliner-reruns" | "-instcombine-lower-dbg-declare" => vec![format!("{name}=0")],
                "--system-header-prefix" | "--no-system-header-prefix" => vec![format!("{name}=sys/")],
                "-fmodule-name" => vec![format!("{name}=//test:mod")],
                "-fcrash-diagnostics-dir" => vec![format!("{name}=/tmp")],
                _ => vec![],
            },
        }
    };

    let mut cases: Vec<Vec<String>> = Vec::new();
    for &(shape, names) in flags::DRIVER.iter().chain(flags::DRIVER_CLANG.iter()) {
        for &name in names {
            if skip_for_host(name) {
                continue;
            }
            for tok in sample_for(shape, name) {
                if tok == "-gsimple-template-names=simple" {
                    continue;
                }
                if NEEDS_LTO.contains(&name) {
                    let lto = if name == "-fvirtual-function-elimination" { "-flto=full" } else { "-flto=thin" };
                    cases.push(vec![lto.into(), "-fvisibility=hidden".into(), tok]);
                } else {
                    cases.push(vec![tok]);
                }
            }
        }
    }
    for &(shape, names) in flags::MLLVM {
        for &name in names {
            if skip_for_host(name) {
                continue;
            }
            for tok in sample_for(shape, name) {
                cases.push(vec!["-mllvm".into(), tok]);
            }
        }
    }
    for &(shape, names) in flags::XCLANG {
        for &name in names {
            if skip_for_host(name) {
                continue;
            }
            for tok in sample_for(shape, name) {
                cases.push(vec!["-Xclang".into(), tok]);
            }
        }
    }
    assert!(cases.len() >= 60, "oracle must exercise the majority of flag rows, got {}", cases.len());

    let root = std::env::temp_dir().join(format!("layr-flag-oracle-{}", rand::random::<u64>()));
    let (d1, d2) = (root.join("dir_alpha"), root.join("dir_beta"));
    std::fs::create_dir_all(&d1).unwrap();
    std::fs::create_dir_all(&d2).unwrap();
    let src = "int oracle_fn(int x) { return x + 1; }\n";
    std::fs::write(d1.join("a.c"), src).unwrap();
    std::fs::write(d2.join("a.c"), src).unwrap();

    let mut verified = 0usize;
    let mut skipped_unsupported = Vec::new();
    for extra in &cases {
        // 1. `-###` oracle: exactly 1 `-cc1` job and zero sidecar output markers.
        let cc1 = Command::new("clang")
            .current_dir(&d1)
            .args(["-###", "-c", "a.c", "-o", "a.o", "-ffile-compilation-dir=."])
            .args(extra)
            .output()
            .unwrap();
        let cc1_stderr = String::from_utf8_lossy(&cc1.stderr);
        if !cc1.status.success() {
            if is_unsupported_by_host_clang(&cc1_stderr) {
                skipped_unsupported.push(extra.clone());
                continue;
            }
            panic!("clang -### failed for {extra:?}: {cc1_stderr}");
        }
        let cc1_jobs = cc1_stderr.lines().filter(|l| l.contains("\"-cc1\"")).count();
        assert_eq!(cc1_jobs, 1, "expected 1 -cc1 job for {extra:?}, got {cc1_jobs}:\n{cc1_stderr}");
        for marker in SIDECAR_CC1_MARKERS {
            assert!(!cc1_stderr.contains(marker), "flag {extra:?} emitted sidecar marker {marker}");
        }

        // 2 & 3. Compile in two directories: empty stdout/stderr, ONLY {a.c, a.o} in dir, identical bytes!
        let mut unsupported_in_cc1 = false;
        for (idx, dir) in [&d1, &d2].into_iter().enumerate() {
            let _ = std::fs::remove_file(dir.join("a.o"));
            let out = Command::new("clang")
                .current_dir(dir)
                .args(["-c", "a.c", "-o", "a.o", "-ffile-compilation-dir=.", "-w"])
                .args(extra)
                .output()
                .unwrap();
            if !out.status.success() {
                let stderr = String::from_utf8_lossy(&out.stderr);
                if idx == 0 && is_unsupported_by_host_clang(&stderr) {
                    let _ = std::fs::remove_file(dir.join("a.o"));
                    skipped_unsupported.push(extra.clone());
                    unsupported_in_cc1 = true;
                    break;
                }
                panic!("clang compile failed for {extra:?}: {stderr}");
            }
            assert!(out.stdout.is_empty(), "flag {extra:?} wrote unexpected stdout: {}", String::from_utf8_lossy(&out.stdout));
            assert!(out.stderr.is_empty(), "flag {extra:?} wrote unexpected stderr: {}", String::from_utf8_lossy(&out.stderr));
            let mut entries: Vec<String> =
                std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
            entries.sort();
            assert_eq!(entries, vec!["a.c", "a.o"], "flag {extra:?} wrote extra sidecar files: {entries:?}");
        }
        if unsupported_in_cc1 {
            continue;
        }
        assert_eq!(
            std::fs::read(d1.join("a.o")).unwrap(),
            std::fs::read(d2.join("a.o")).unwrap(),
            "flag {extra:?} produced directory-dependent object bytes"
        );
        verified += 1;
    }
    assert!(
        verified >= 55 && verified > skipped_unsupported.len(),
        "oracle verified only {verified} cases (skipped {} unsupported: {skipped_unsupported:?})",
        skipped_unsupported.len(),
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn allow_flags_denies_config_coverage_native_and_link_does_not_flood_reasons() {
    let home = std::env::temp_dir().join(format!("layr-ac-hazard-{}", rand::random::<u64>()));
    let repo = Repo::init(&home, "app").unwrap();
    let main_dir = PathBuf::from(&repo.get_line("main").unwrap().unwrap().path);
    std::fs::write(main_dir.join("a.c"), "int f(void) { return 1; }\n").unwrap();
    std::fs::write(
        main_dir.join("layr.toml"),
        "[action_cache]\nallow_flags = [\"--config=./x.cfg\", \"--coverage\", \"-march=native\", \"-fplugin=bad.so\", \"-fcustom-safe\"]\n",
    ).unwrap();

    for bad in ["--config=./x.cfg", "--coverage", "-march=native", "-fplugin=bad.so"] {
        let err = parse_cacheable_compile(
            &repo.db,
            "clang",
            &["-c".into(), "a.c".into(), "-o".into(), "a.o".into(), bad.into()],
            &main_dir,
        )
        .expect_err("hazard flag must be denied even when listed in allow_flags");
        assert!(err.iter().any(|r| r.contains("denied hazard flag") && r.contains(bad)), "got: {err:?}");
    }
    // Link command (no -c) must return ONLY ["no -c"], never flooding linker flags into reasons.
    let link_err = parse_cacheable_compile(
        &repo.db,
        "clang++",
        &["a.o".into(), "-o".into(), "app".into(), "-L/usr/lib".into(), "-Wl,--gc-sections".into(), "-fuse-ld=lld".into()],
        &main_dir,
    )
    .unwrap_err();
    assert_eq!(link_err, vec!["no -c".to_string()]);
    // u64::MAX cap must not overflow hysteresis calculation.
    enforce_action_cache_budget(&repo.db, &main_dir, Some(u64::MAX), &[]);
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn literal_has_include_and_collapsed_shadows_stay_sound() {
    let co = Checkout::new("probes-and-shadows");
    fs::create_dir_all(co.root.join("inc1")).unwrap();
    fs::create_dir_all(co.root.join("inc2/nested")).unwrap();
    fs::write(co.root.join("inc2/nested/val.h"), "#define VAL 7\n").unwrap();
    fs::write(
        co.root.join("src/probe.c"),
        "#if __has_include(\"opt.h\")\n#include \"opt.h\"\n#else\n#define OPT 1\n#endif\n#include \"nested/val.h\"\nint f(void) { return VAL + OPT; }\n",
    )
    .unwrap();
    let args = |out: &str| -> Vec<String> {
        vec![
            "clang".into(),
            "-c".into(),
            "-I../../inc1".into(),
            "-I../../inc2".into(),
            "-MD".into(),
            "-MF".into(),
            format!("{out}.d"),
            "../../src/probe.c".into(),
            "-o".into(),
            out.into(),
        ]
    };
    let cwd = co.out("A");
    assert_eq!(co.build(&cwd, &args("obj/p.o")), Ok("miss"));
    assert_eq!(co.build(&cwd, &args("obj/p.o")), Ok("hit"));
    assert_eq!(ActionCache::stats(&co.repo.db).unwrap().direct_hits, 1);

    // Prefix-collapsed shadow probe must record `inc1/nested` rather than `inc1/nested/val.h`.
    let dm_oid = co
        .repo
        .db
        .query_opt("SELECT object_id FROM action_cache WHERE key LIKE 'dm:%' LIMIT 1", [], |r| r.get::<_, String>(0))
        .unwrap()
        .expect("direct manifest row must exist");
    let raw = co.repo.pool.get_blob(&layr_objects::ObjectId::from_hex(&dm_oid).unwrap()).unwrap();
    let manifest: DirectManifest = serde_json::from_slice(&raw).unwrap();
    let collapsed = cwd.join("../../inc1/nested");
    let absent = manifest.search.absent_paths();
    assert!(absent.contains(&collapsed), "expected collapsed probe {collapsed:?} in {absent:?}");
    assert!(!absent.iter().any(|p| p.ends_with("inc1/nested/val.h")), "uncollapsed leaf probe must not appear: {absent:?}");

    // Creating the previously absent `__has_include("opt.h")` file must invalidate Direct Mode.
    fs::write(co.root.join("inc1/opt.h"), "#define OPT 9\n").unwrap();
    assert_eq!(co.build(&cwd, &args("obj/p.o")), Ok("miss"));

    // Creating a shadowing header under the collapsed `inc1/nested` directory must also invalidate.
    assert_eq!(co.build(&cwd, &args("obj/p.o")), Ok("hit"));
    fs::create_dir_all(co.root.join("inc1/nested")).unwrap();
    fs::write(co.root.join("inc1/nested/val.h"), "#define VAL 99\n").unwrap();
    assert_eq!(co.build(&cwd, &args("obj/p.o")), Ok("miss"));

    // Macro-computed `__has_include(MACRO)` must fail closed (zero Direct Mode hits).
    fs::write(
        co.root.join("src/macro_probe.c"),
        "#define OPT_HDR \"opt.h\"\n#if __has_include(OPT_HDR)\nint g(void) { return 1; }\n#else\nint g(void) { return 2; }\n#endif\n",
    )
    .unwrap();
    let margs: Vec<String> =
        vec!["clang".into(), "-c".into(), "-I../../inc1".into(), "../../src/macro_probe.c".into(), "-o".into(), "obj/m.o".into()];
    let before_direct = ActionCache::stats(&co.repo.db).unwrap().direct_hits;
    assert_eq!(co.build(&cwd, &margs), Ok("miss"));
    assert_eq!(co.build(&cwd, &margs), Ok("hit"));
    assert_eq!(ActionCache::stats(&co.repo.db).unwrap().direct_hits, before_direct);
}

#[test]
fn defaults_cache_limit_gb_zero_makes_action_cache_unlimited() {
    let co = Checkout::new("budget-zero");
    let cwd = co.out("A");
    let home = co.root.join("home");
    let cfg_path = home.join("config.toml");
    // Explicit `defaults.cache_limit_gb = 100` keeps the 4096 MiB action cache default.
    let orig = fs::read_to_string(&cfg_path).unwrap();
    let capped = orig.replace("cache_limit_gb = 0", "cache_limit_gb = 100");
    assert!(capped.contains("cache_limit_gb = 100"));
    fs::write(&cfg_path, &capped).unwrap();
    assert_eq!(effective_action_cache_budget(&co.repo.db, &cwd, None), Some(DEFAULT_ACTION_CACHE_MAX_MB * 1024 * 1024));
    // Explicit `defaults.cache_limit_gb = 0` disables the hardcoded 4096 MiB action cache cap.
    let unlimited = capped.replace("cache_limit_gb = 100", "cache_limit_gb = 0");
    assert!(unlimited.contains("cache_limit_gb = 0"));
    fs::write(&cfg_path, &unlimited).unwrap();
    assert_eq!(effective_action_cache_budget(&co.repo.db, &cwd, None), None);
    // Explicit `[action_cache] max_mb` still takes precedence over global defaults.
    fs::write(co.repo.project_dir.join("layr.toml"), "[action_cache]\nmax_mb = 512\n").unwrap();
    assert_eq!(effective_action_cache_budget(&co.repo.db, &cwd, None), Some(512 * 1024 * 1024));
}

#[test]
fn uncacheable_direct_manifest_is_memoized_and_recovers_after_header_edit() {
    let co = Checkout::new("dm-uncacheable-memo");
    fs::create_dir_all(co.root.join("inc")).unwrap();
    fs::create_dir_all(co.root.join("src")).unwrap();
    let hdr = co.root.join("inc/stamp.h");
    fs::write(
        &hdr,
        "#define OPT_HDR \"opt.h\"\n#if __has_include(OPT_HDR)\nstatic const int kStamp = 1;\n#else\nstatic const int kStamp = 2;\n#endif\n",
    )
    .unwrap();
    fs::write(co.root.join("src/u.c"), "#include \"stamp.h\"\nint get_stamp(void) { return kStamp; }\n").unwrap();
    let cwd = co.out("A");
    let args: Vec<String> =
        vec!["clang".into(), "-c".into(), "-I../../inc".into(), "../../src/u.c".into(), "-o".into(), "obj/u.o".into()];
    let ctx = ActionExecCtx { cwd: cwd.clone(), ..ActionExecCtx::from_current_process() };
    let miss1 = match ActionCache::lookup_in_ctx(&co.repo.pool, &co.repo.db, &args, &ctx, None).unwrap() {
        ActionLookupOutcome::Miss(m) => m,
        other => panic!("expected miss, got {other:?}"),
    };
    compile(&cwd, &args);
    ActionCache::store_prepared(&co.repo.pool, &co.repo.db, &miss1).unwrap().expect("cc entry stored");
    let dm_count = |co: &Checkout| -> i64 {
        co.repo
            .db
            .read(|conn| Ok(conn.query_row("SELECT COUNT(*) FROM action_cache WHERE key LIKE 'dm:%'", [], |r| r.get(0))?))
            .unwrap()
    };
    assert_eq!(dm_count(&co), 0);
    assert!(is_direct_uncacheable(&miss1.direct_key, &miss1.action_key));

    // Replays hit `cc:` and remain memoized without creating a `dm:` manifest.
    assert_eq!(co.build(&cwd, &args), Ok("hit"));
    assert_eq!(co.build(&cwd, &args), Ok("hit"));
    assert_eq!(dm_count(&co), 0);
    assert!(is_direct_uncacheable(&miss1.direct_key, &miss1.action_key));

    // Replacing macro-computed probe with a fixed header changes `action_key`, bypasses the old memo, stores `dm:`, and hits directly.
    fs::write(&hdr, "static const int kStamp = 3;\n").unwrap();
    let miss2 = match ActionCache::lookup_in_ctx(&co.repo.pool, &co.repo.db, &args, &ctx, None).unwrap() {
        ActionLookupOutcome::Miss(m) => m,
        other => panic!("expected miss after header edit, got {other:?}"),
    };
    assert_ne!(miss2.action_key, miss1.action_key);
    assert!(!is_direct_uncacheable(&miss2.direct_key, &miss2.action_key));
    compile(&cwd, &args);
    ActionCache::store_prepared(&co.repo.pool, &co.repo.db, &miss2).unwrap().expect("updated cc entry stored");
    assert_eq!(dm_count(&co), 1);

    let before_direct = ActionCache::stats(&co.repo.db).unwrap().direct_hits;
    assert_eq!(co.build(&cwd, &args), Ok("hit"));
    assert_eq!(ActionCache::stats(&co.repo.db).unwrap().direct_hits, before_direct + 1);
}

#[test]
fn real_clang_direct_mode_mutation_matrix_zero_false_hits() {
    if !system_clang() {
        return;
    }
    let co = Checkout::new("dm-mutations");
    let a = co.out("A");
    let run_ctx = |cwd: &Path, ctx: &ActionExecCtx, args: &[String]| -> (String, Vec<u8>) {
        let before_dh = ActionCache::stats(&co.repo.db).unwrap().direct_hits;
        let compile_with_ctx = || {
            let mut cmd = Command::new(&args[0]);
            cmd.args(&args[1..]).current_dir(cwd);
            ActionExecCtx::apply_env(&mut cmd, &ctx.env);
            let out = cmd.output().unwrap();
            assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
        };
        let kind = match ActionCache::lookup_in_ctx(&co.repo.pool, &co.repo.db, args, ctx, None).unwrap() {
            ActionLookupOutcome::Hit { .. } => {
                if ActionCache::stats(&co.repo.db).unwrap().direct_hits > before_dh {
                    "direct"
                } else {
                    "pp"
                }
            }
            ActionLookupOutcome::Miss(miss) => {
                compile_with_ctx();
                let _ = ActionCache::store_prepared(&co.repo.pool, &co.repo.db, &miss).unwrap();
                "miss"
            }
            ActionLookupOutcome::Passthrough { .. } => {
                compile_with_ctx();
                "pass"
            }
        };
        let obj = fs::read(cwd.join("obj/case.o")).unwrap();
        let _ = fs::remove_file(cwd.join("obj/case.o"));
        (kind.into(), obj)
    };
    let mk_args = |src: &str, extra: &[&str]| -> Vec<String> {
        let mut v = vec!["clang++".into(), "-std=c++20".into(), "-MMD".into(), "-MF".into(), "obj/case.o.d".into()];
        v.extend(extra.iter().map(|s| s.to_string()));
        v.extend(["-c".into(), src.into(), "-o".into(), "obj/case.o".into()]);
        v
    };
    let base_ctx = ActionExecCtx { cwd: a.clone(), ..ActionExecCtx::from_current_process() };

    // 1. Non-UTF-8 MacRoman bytes + __TIME__ in source (passthrough) and header (uncacheable dm:).
    let macroman_src = co.root.join("src/mt.cc");
    fs::write(&macroman_src, b"/* CA\x92s */\nconst char *t() { return __TIME__; }\n").unwrap();
    let (k, _) = run_ctx(&a, &base_ctx, &mk_args("../../src/mt.cc", &[]));
    assert_eq!(k, "pass", "MacRoman + __TIME__ in source must pass through");

    let hdr_mt = co.root.join("src/mt.h");
    fs::write(&hdr_mt, b"/* CA\x92s */\nstatic const char kT[] = __TIME__;\n").unwrap();
    fs::write(co.root.join("src/mt_inc.cc"), "#include \"mt.h\"\nconst char *t() { return kT; }\n").unwrap();
    let mt_args = mk_args("../../src/mt_inc.cc", &[]);
    assert_eq!(run_ctx(&a, &base_ctx, &mt_args).0, "pass", "MacRoman + __TIME__ in header must pass through");

    // Helper for mutation cases where creating `opt_path` MUST flip Direct Mode hit -> miss with new .o.
    let assert_direct_invalidates =
        |name: &str, src_bytes: &[u8], extra: &[&str], opt_path: &Path, opt_body: &str, ctx: &ActionExecCtx| {
            let src = co.root.join(format!("src/{name}.cc"));
            fs::write(&src, src_bytes).unwrap();
            let rel = format!("../../src/{name}.cc");
            let args = mk_args(&rel, extra);
            let (k1, o1) = run_ctx(&a, ctx, &args);
            assert_eq!(k1, "miss", "{name}: first compile");
            let (k2, o2) = run_ctx(&a, ctx, &args);
            assert_eq!(k2, "direct", "{name}: repeat compile must be direct hit");
            assert_eq!(o1, o2, "{name}: identical bytes");
            if let Some(p) = opt_path.parent() {
                fs::create_dir_all(p).unwrap();
            }
            fs::write(opt_path, opt_body).unwrap();
            let (k3, o3) = run_ctx(&a, ctx, &args);
            assert_eq!(k3, "miss", "{name}: creating {} must invalidate direct hit", opt_path.display());
            assert_ne!(o1, o3, "{name}: recompiled object must reflect new header");
        };

    // 2..8: Lexer edge cases (digit separators, raw strings, #pragma, #if!, \ \n, /* */ in #if, bare \r).
    let inc = co.root.join("inc_lex");
    fs::create_dir_all(&inc).unwrap();
    let lex_cases: &[(&str, &[u8])] = &[
        (
            "digit_sep",
            b"int n = 10'000; // don't touch src/*.h\n#if __has_include(\"opt_d.h\")\n#include \"opt_d.h\"\n#else\n#define V 1\n#endif\nint f() { return V + n; }\n",
        ),
        (
            "raw_str",
            b"const char *s = R\"(a\"b /* not comment)\";\nconst char8_t *t = u8R\"d(x\"y)d\";\n#if __has_include(\"opt_r.h\")\n#include \"opt_r.h\"\n#else\n#define V 1\n#endif\nint f() { return V + s[0] + static_cast<int>(t[0]); }\n",
        ),
        (
            "pragma_apos",
            b"#pragma mark Don't\n#if 0\n#error Don't\n#endif\n#if __has_include(\"opt_p.h\")\n#include \"opt_p.h\"\n#else\n#define V 1\n#endif\nint f() { return V; }\n",
        ),
        (
            "if_bang",
            b"#if!__has_include(<opt_b.h>)\n#define V 1\n#else\n#include <opt_b.h>\n#endif\nint f() { return V; }\n",
        ),
        (
            "ml_comment_if",
            b"#if /* line1\nline2 */ __has_include(<opt_c.h>)\n#include <opt_c.h>\n#else\n#define V 1\n#endif\nint f() { return V; }\n",
        ),
        (
            "bare_cr",
            b"#if __has_include(<opt_cr.h>)\r#include <opt_cr.h>\r#else\r#define V 1\r#endif\rint f() { return V; }\r",
        ),
    ];
    let opt_names = ["opt_d.h", "opt_r.h", "opt_p.h", "opt_b.h", "opt_c.h", "opt_cr.h"];
    for ((name, src), opt) in lex_cases.iter().zip(opt_names) {
        assert_direct_invalidates(name, src, &["-I../../inc_lex"], &inc.join(opt), "#define V 9\n", &base_ctx);
    }
    // Trailing horizontal whitespace between `\` and `\n` fails closed to pp.
    let ws_src = co.root.join("src/ws_splice.cc");
    fs::write(
        &ws_src,
        b"#if __has_\\   \t\ninclude(<opt_w.h>)\n#include <opt_w.h>\n#else\n#define V 1\n#endif\nint f() { return V; }\n",
    )
    .unwrap();
    let ws_args = mk_args("../../src/ws_splice.cc", &["-I../../inc_lex"]);
    let (wk1, wo1) = run_ctx(&a, &base_ctx, &ws_args);
    assert_eq!(wk1, "miss");
    assert_eq!(run_ctx(&a, &base_ctx, &ws_args).0, "pp", "ws_splice must fail closed to pp");
    fs::write(inc.join("opt_w.h"), "#define V 9\n").unwrap();
    let (wk2, wo2) = run_ctx(&a, &base_ctx, &ws_args);
    assert_eq!(wk2, "miss");
    assert_ne!(wo1, wo2);

    // 9. CPATH env var search root.
    let cpath_dir = co.root.join("cpath_inc");
    fs::create_dir_all(&cpath_dir).unwrap();
    let mut cpath_ctx = base_ctx.clone();
    cpath_ctx.env.insert("CPATH".into(), cpath_dir.to_string_lossy().into_owned());
    assert_direct_invalidates(
        "cpath_probe",
        b"#if __has_include(<cp_opt.h>)\n#include <cp_opt.h>\n#else\n#define V 1\n#endif\nint f() { return V; }\n",
        &[],
        &cpath_dir.join("cp_opt.h"),
        "#define V 42\n",
        &cpath_ctx,
    );

    // 10. Angle `<opt.h>` ignores file beside source and tracks `-I` root.
    let ang_src_dir = co.root.join("src/ang");
    let ang_inc = co.root.join("ang_inc");
    fs::create_dir_all(&ang_src_dir).unwrap();
    fs::create_dir_all(&ang_inc).unwrap();
    fs::write(ang_src_dir.join("ang_opt.h"), "#define V 999\n").unwrap();
    assert_direct_invalidates(
        "ang/main",
        b"#if __has_include(<ang_opt.h>)\n#include <ang_opt.h>\n#else\n#define V 1\n#endif\nint f() { return V; }\n",
        &["-I../../ang_inc"],
        &ang_inc.join("ang_opt.h"),
        "#define V 7\n",
        &base_ctx,
    );

    // 11. `__has_include_next` with `-Iinc -Iinc/sub` and ambiguous double-root include.
    let ninc = co.root.join("next_inc");
    fs::create_dir_all(ninc.join("sub")).unwrap();
    fs::write(ninc.join("opt_n.h"), "#define V 100\n").unwrap();
    fs::write(ninc.join("sub/a.h"), "#if __has_include_next(<opt_n.h>)\n#include_next <opt_n.h>\n#else\n#define V 1\n#endif\n")
        .unwrap();
    assert_direct_invalidates(
        "inext_sub",
        b"#include <sub/a.h>\nint f() { return V; }\n",
        &["-I../../next_inc", "-I../../next_inc/sub"],
        &ninc.join("sub/opt_n.h"),
        "#define V 55\n",
        &base_ctx,
    );
    fs::write(co.root.join("src/inext_ambig.cc"), "#include <sub/a.h>\n#include <a.h>\nint f() { return V; }\n").unwrap();
    let amb_args = mk_args("../../src/inext_ambig.cc", &["-I../../next_inc", "-I../../next_inc/sub"]);
    assert_eq!(run_ctx(&a, &base_ctx, &amb_args).0, "miss");
    assert_eq!(run_ctx(&a, &base_ctx, &amb_args).0, "pp", "ambiguous root for __has_include_next must fail closed");

    // 12. `__has_include_next` in main file with `-Iinc -I../..` starts at root 0.
    let minc = co.root.join("main_inext_inc");
    fs::create_dir_all(&minc).unwrap();
    assert_direct_invalidates(
        "inext_main",
        b"#if __has_include_next(<m_opt.h>)\n#include_next <m_opt.h>\n#else\n#define V 1\n#endif\nint f() { return V; }\n",
        &["-I../../main_inext_inc", "-I../.."],
        &minc.join("m_opt.h"),
        "#define V 23\n",
        &base_ctx,
    );

    // 13. ENOTDIR `<version/opt.h>` fails closed (never collapses to Absent).
    let (e1, e2) = (co.root.join("enot1"), co.root.join("enot2"));
    fs::create_dir_all(&e1).unwrap();
    fs::create_dir_all(e2.join("version")).unwrap();
    fs::write(e1.join("version"), "regular file").unwrap();
    fs::write(
        co.root.join("src/enot.cc"),
        "#if __has_include(<version/opt.h>)\n#include <version/opt.h>\n#else\n#define V 1\n#endif\nint f() { return V; }\n",
    )
    .unwrap();
    let enot_args = mk_args("../../src/enot.cc", &["-I../../enot1", "-I../../enot2"]);
    let (ek1, eo1) = run_ctx(&a, &base_ctx, &enot_args);
    assert_eq!(ek1, "miss");
    assert_eq!(run_ctx(&a, &base_ctx, &enot_args).0, "pp", "ENOTDIR must fail closed");
    fs::write(e2.join("version/opt.h"), "#define V 88\n").unwrap();
    let (ek2, eo2) = run_ctx(&a, &base_ctx, &enot_args);
    assert_eq!(ek2, "miss");
    assert_ne!(eo1, eo2);

    // 14. Shared P1-6: `sub/a.h` -> `"b.h"` includer-dir shadowing.
    let p16_sub = co.root.join("src/p16sub");
    let p16_inc = co.root.join("p16inc");
    fs::create_dir_all(&p16_sub).unwrap();
    fs::create_dir_all(&p16_inc).unwrap();
    fs::write(p16_inc.join("b.h"), "#define V 1\n").unwrap();
    fs::write(p16_sub.join("a.h"), "#if __has_include(\"b.h\")\n#include \"b.h\"\n#endif\n").unwrap();
    assert_direct_invalidates(
        "p16_main",
        b"#include \"p16sub/a.h\"\nint f() { return V; }\n",
        &["-I../../p16inc"],
        &p16_sub.join("b.h"),
        "#define V 77\n",
        &base_ctx,
    );

    // 15. Directory collision (`r1/ios/` dir vs `r2/ios` header) invalidates when replaced by a file.
    let (d1, d2) = (co.root.join("dc1"), co.root.join("dc2"));
    fs::create_dir_all(d1.join("ios")).unwrap();
    fs::create_dir_all(&d2).unwrap();
    fs::write(d2.join("ios"), "#define V 1\n").unwrap();
    fs::write(co.root.join("src/dc.cc"), "#include <ios>\nint f() { return V; }\n").unwrap();
    let dc_args = mk_args("../../src/dc.cc", &["-I../../dc1", "-I../../dc2"]);
    let (dk1, do1) = run_ctx(&a, &base_ctx, &dc_args);
    assert_eq!(dk1, "miss");
    assert_eq!(run_ctx(&a, &base_ctx, &dc_args).0, "direct");
    fs::remove_dir(d1.join("ios")).unwrap();
    fs::write(d1.join("ios"), "#define V 66\n").unwrap();
    let (dk2, do2) = run_ctx(&a, &base_ctx, &dc_args);
    assert_eq!(dk2, "miss");
    assert_ne!(do1, do2);

    // 16. P3-13: __VA_ARGS__ paste, multi-macro indirection, and `-D` define hazards fail closed.
    let p3_inc = co.root.join("p3inc");
    fs::create_dir_all(&p3_inc).unwrap();
    let p3_cases: &[(&str, &[u8], &[&str])] = &[
        (
            "va_paste",
            b"#define P(...) __has_ ## __VA_ARGS__\n#if P(include)(<p3_1.h>)\n#include <p3_1.h>\n#else\n#define V 1\n#endif\nint f() { return V; }\n",
            &["-I../../p3inc"],
        ),
        (
            "macro_ind",
            b"#define CAT(a,b) a ## b\n#define CHECK CAT(__has_,include)\n#if CHECK(<p3_2.h>)\n#include <p3_2.h>\n#else\n#define V 1\n#endif\nint f() { return V; }\n",
            &["-I../../p3inc"],
        ),
        (
            "d_probe",
            b"#if PROBE\n#include <p3_3.h>\n#else\n#define V 1\n#endif\nint f() { return V; }\n",
            &["-I../../p3inc", "-DPROBE=__has_include(<p3_3.h>)"],
        ),
        (
            "d_paste",
            b"#if PASTE(__has_,include)(<p3_4.h>)\n#include <p3_4.h>\n#else\n#define V 1\n#endif\nint f() { return V; }\n",
            &["-I../../p3inc", "-DPASTE(a,b)=a##b"],
        ),
    ];
    for (idx, (name, body, extra)) in p3_cases.iter().enumerate() {
        let src = co.root.join(format!("src/{name}.cc"));
        fs::write(&src, body).unwrap();
        let rel = format!("../../src/{name}.cc");
        let args = mk_args(&rel, extra);
        let (k1, o1) = run_ctx(&a, &base_ctx, &args);
        assert_eq!(k1, "miss", "{name}");
        assert_eq!(run_ctx(&a, &base_ctx, &args).0, "pp", "{name} must never hit direct mode");
        fs::write(p3_inc.join(format!("p3_{}.h", idx + 1)), "#define V 5\n").unwrap();
        let (k2, o2) = run_ctx(&a, &base_ctx, &args);
        assert_eq!(k2, "miss", "{name}: creating probed header must miss");
        assert_ne!(o1, o2, "{name}");
    }

    // 17. P1-8: TOCTOU source edit between lookup and store returns Ok(None) / Retryable without poisoning.
    let toctou = co.root.join("src/toctou.cc");
    fs::write(&toctou, "int f() { return 1; }\n").unwrap();
    let t_args = mk_args("../../src/toctou.cc", &[]);
    let ActionLookupOutcome::Miss(t_miss) =
        ActionCache::lookup_in_ctx(&co.repo.pool, &co.repo.db, &t_args, &base_ctx, None).unwrap()
    else {
        panic!("expected miss");
    };
    fs::write(&toctou, "int f() { return 2; }\n").unwrap();
    compile(&a, &t_args);
    assert!(ActionCache::store_prepared(&co.repo.pool, &co.repo.db, &t_miss).unwrap().is_none());
    assert!(matches!(
        store_direct_manifest(&co.repo.pool, &co.repo.db, &t_miss, t_miss.depfile.as_deref(), None, false).unwrap(),
        DirectStoreOutcome::Retryable
    ));
    assert!(!is_direct_uncacheable(&t_miss.direct_key, &t_miss.action_key));
    fs::write(&toctou, "int f() { return 1; }\n").unwrap();
    let (tk1, _) = run_ctx(&a, &base_ctx, &t_args);
    assert_eq!(tk1, "miss", "must not cache V2 object under V1 key");
    let (tk2, _) = run_ctx(&a, &base_ctx, &t_args);
    assert_eq!(tk2, "direct", "reverted V1 compile must store and hit directly");

    // 18. P2-12: transient unreadable header during manifest store is Retryable and recovers.
    #[cfg(unix)]
    unsafe {
        if libc::geteuid() != 0 {
            use std::os::unix::fs::PermissionsExt;
            let io_hdr = co.root.join("src/io_tmp.h");
            let io_src = co.root.join("src/io_tmp.cc");
            fs::write(&io_hdr, "#define IO_V 1\n").unwrap();
            fs::write(&io_src, "#include \"io_tmp.h\"\nint f() { return IO_V; }\n").unwrap();
            let io_args = mk_args("../../src/io_tmp.cc", &[]);
            let ActionLookupOutcome::Miss(io_miss) =
                ActionCache::lookup_in_ctx(&co.repo.pool, &co.repo.db, &io_args, &base_ctx, None).unwrap()
            else {
                panic!("expected miss");
            };
            compile(&a, &io_args);
            fs::set_permissions(&io_hdr, fs::Permissions::from_mode(0o000)).unwrap();
            let res =
                store_direct_manifest(&co.repo.pool, &co.repo.db, &io_miss, io_miss.depfile.as_deref(), None, false).unwrap();
            fs::set_permissions(&io_hdr, fs::Permissions::from_mode(0o644)).unwrap();
            assert!(matches!(res, DirectStoreOutcome::Retryable), "chmod 000 must be Retryable");
            assert!(!is_direct_uncacheable(&io_miss.direct_key, &io_miss.action_key));
            // chmod changed ctime, so the old prepared miss stays Retryable and a fresh lookup recovers.
            assert!(matches!(
                store_direct_manifest(&co.repo.pool, &co.repo.db, &io_miss, io_miss.depfile.as_deref(), None, false).unwrap(),
                DirectStoreOutcome::Retryable
            ));
            assert_eq!(run_ctx(&a, &base_ctx, &io_args).0, "miss");
            assert_eq!(run_ctx(&a, &base_ctx, &io_args).0, "direct");
        }
    }
}

#[test]
fn real_clang_direct_mode_round2_regressions() {
    if !system_clang() {
        return;
    }
    let co = Checkout::new("dm-r2");
    let a = co.out("A");
    let base_ctx = ActionExecCtx { cwd: a.clone(), ..ActionExecCtx::from_current_process() };
    let run_ctx = |args: &[String]| -> (String, Vec<u8>) {
        let before_dh = ActionCache::stats(&co.repo.db).unwrap().direct_hits;
        let kind = match ActionCache::lookup_in_ctx(&co.repo.pool, &co.repo.db, args, &base_ctx, None).unwrap() {
            ActionLookupOutcome::Hit { .. } => {
                if ActionCache::stats(&co.repo.db).unwrap().direct_hits > before_dh {
                    "direct"
                } else {
                    "pp"
                }
            }
            ActionLookupOutcome::Miss(miss) => {
                compile(&a, args);
                let _ = ActionCache::store_prepared(&co.repo.pool, &co.repo.db, &miss).unwrap();
                "miss"
            }
            ActionLookupOutcome::Passthrough { .. } => {
                compile(&a, args);
                "pass"
            }
        };
        let obj = fs::read(a.join("obj/case.o")).unwrap();
        let _ = fs::remove_file(a.join("obj/case.o"));
        (kind.into(), obj)
    };
    let mk_args = |compiler: &str, std_flag: &str, src: &str, extra: &[&str]| -> Vec<String> {
        let mut v = vec![compiler.into(), std_flag.into(), "-MMD".into(), "-MF".into(), "obj/case.o.d".into()];
        v.extend(extra.iter().map(|s| s.to_string()));
        v.extend(["-c".into(), src.into(), "-o".into(), "obj/case.o".into()]);
        v
    };
    let assert_never_direct_then_updates = |name: &str, args: &[String], opt_path: &Path, opt_body: &str| {
        let (k1, o1) = run_ctx(args);
        assert_eq!(k1, "miss", "{name}: first compile");
        let (k2, _) = run_ctx(args);
        assert_eq!(k2, "pp", "{name}: must fail closed to pp");
        if let Some(p) = opt_path.parent() {
            fs::create_dir_all(p).unwrap();
        }
        fs::write(opt_path, opt_body).unwrap();
        let (k3, o3) = run_ctx(args);
        assert_eq!(k3, "miss", "{name}: creating {} must miss", opt_path.display());
        assert_ne!(o1, o3, "{name}: new object must differ");
    };
    let assert_direct_invalidates = |name: &str, args: &[String], opt_path: &Path, opt_body: &str| {
        let (k1, o1) = run_ctx(args);
        assert_eq!(k1, "miss", "{name}: first compile");
        let (k2, o2) = run_ctx(args);
        assert_eq!(k2, "direct", "{name}: second compile must be direct hit");
        assert_eq!(o1, o2, "{name}: identical bytes");
        if let Some(p) = opt_path.parent() {
            fs::create_dir_all(p).unwrap();
        }
        fs::write(opt_path, opt_body).unwrap();
        let (k3, o3) = run_ctx(args);
        assert_eq!(k3, "miss", "{name}: creating {} must invalidate direct hit", opt_path.display());
        assert_ne!(o1, o3, "{name}: new object must differ");
    };

    // P0-1: `/*` inside `#pragma mark` (source and header) fails closed.
    let inc = co.root.join("r2_inc");
    fs::create_dir_all(&inc).unwrap();
    fs::write(
        co.root.join("src/p01_src.cc"),
        "#pragma mark - see src/*.h\n#if __has_include(\"p01a.h\")\n#include \"p01a.h\"\n#else\n#define V 1\n#endif\n/* end */\nint f() { return V; }\n",
    )
    .unwrap();
    assert_never_direct_then_updates(
        "p01_src",
        &mk_args("clang++", "-std=c++20", "../../src/p01_src.cc", &["-I../../r2_inc"]),
        &inc.join("p01a.h"),
        "#define V 9\n",
    );
    fs::write(
        co.root.join("src/p01_hdr.h"),
        "#pragma mark - see src/*.h\n#if __has_include(\"p01b.h\")\n#include \"p01b.h\"\n#else\n#define V 1\n#endif\n/* end */\n",
    )
    .unwrap();
    fs::write(co.root.join("src/p01_hdr.cc"), "#include \"p01_hdr.h\"\nint f() { return V; }\n").unwrap();
    assert_never_direct_then_updates(
        "p01_hdr",
        &mk_args("clang++", "-std=c++20", "../../src/p01_hdr.cc", &["-I../../r2_inc"]),
        &inc.join("p01b.h"),
        "#define V 9\n",
    );
    fs::write(
        co.root.join("src/p01_ok.cc"),
        "#pragma pack(1) /* push packing of 1 byte */\n#pragma pack() /* pop packing */\n#pragma once // see src/*.h\n#if __has_include(\"p01c.h\")\n#include \"p01c.h\"\n#else\n#define V 1\n#endif\nint f() { return V; }\n",
    )
    .unwrap();
    assert_direct_invalidates(
        "p01_pragma_comment",
        &mk_args("clang++", "-std=c++20", "../../src/p01_ok.cc", &["-I../../r2_inc"]),
        &inc.join("p01c.h"),
        "#define V 5\n",
    );

    // P0-2: UTF-8 BOM on line 1 (source and header).
    fs::write(
        co.root.join("src/p02_src.cc"),
        b"\xEF\xBB\xBF#if __has_include(\"p02a.h\")\n#include \"p02a.h\"\n#else\n#define V 1\n#endif\nint f() { return V; }\n",
    )
    .unwrap();
    assert_direct_invalidates(
        "p02_src",
        &mk_args("clang++", "-std=c++20", "../../src/p02_src.cc", &["-I../../r2_inc"]),
        &inc.join("p02a.h"),
        "#define V 8\n",
    );
    fs::write(
        co.root.join("src/p02_hdr.h"),
        b"\xEF\xBB\xBF#if __has_include(\"p02b.h\")\n#include \"p02b.h\"\n#else\n#define V 1\n#endif\n",
    )
    .unwrap();
    fs::write(co.root.join("src/p02_hdr.cc"), "#include \"p02_hdr.h\"\nint f() { return V; }\n").unwrap();
    assert_direct_invalidates(
        "p02_hdr",
        &mk_args("clang++", "-std=c++20", "../../src/p02_hdr.cc", &["-I../../r2_inc"]),
        &inc.join("p02b.h"),
        "#define V 8\n",
    );

    // P0-3: Subframework `Foo.framework/Frameworks/Bar.framework/Headers/opt.h`.
    let fw = co.root.join("r2_fw");
    fs::create_dir_all(fw.join("Foo.framework/Headers")).unwrap();
    fs::write(
        fw.join("Foo.framework/Headers/Foo.h"),
        "#if __has_include(<Bar/opt.h>)\n#include <Bar/opt.h>\n#else\n#define V 1\n#endif\n",
    )
    .unwrap();
    fs::write(co.root.join("src/p03.cc"), "#include <Foo/Foo.h>\nint f() { return V; }\n").unwrap();
    assert_direct_invalidates(
        "p03_subfw",
        &mk_args("clang++", "-std=c++20", "../../src/p03.cc", &["-F../../r2_fw"]),
        &fw.join("Foo.framework/Frameworks/Bar.framework/Headers/opt.h"),
        "#define V 77\n",
    );

    // P1-4: Probe TOCTOU during compile (creating probed header after lookup, before store).
    let p14_src = co.root.join("src/p14.cc");
    let p14_opt = inc.join("p14_opt.h");
    fs::write(
        &p14_src,
        "#if __has_include(<p14_opt.h>)\n#include <p14_opt.h>\n#else\n#define V 1\n#endif\nint f() { return V; }\n",
    )
    .unwrap();
    let p14_args = mk_args("clang++", "-std=c++20", "../../src/p14.cc", &["-I../../r2_inc"]);
    let ActionLookupOutcome::Miss(p14_miss) =
        ActionCache::lookup_in_ctx(&co.repo.pool, &co.repo.db, &p14_args, &base_ctx, None).unwrap()
    else {
        panic!("expected miss for p14");
    };
    compile(&a, &p14_args);
    fs::write(&p14_opt, "#define V 44\n").unwrap();
    assert!(ActionCache::store_prepared(&co.repo.pool, &co.repo.db, &p14_miss).unwrap().is_none());
    assert!(matches!(
        store_direct_manifest(&co.repo.pool, &co.repo.db, &p14_miss, p14_miss.depfile.as_deref(), None, false).unwrap(),
        DirectStoreOutcome::Retryable
    ));
    assert!(!is_direct_uncacheable(&p14_miss.direct_key, &p14_miss.action_key));
    let (p14_k, _) = run_ctx(&p14_args);
    assert_eq!(p14_k, "miss", "probe TOCTOU must not store stale manifest");
    assert_eq!(run_ctx(&p14_args).0, "direct");

    // P1-5: Header TOCTOU during compile (both before-compile-reverted and after-compile edits).
    let p15_hdr = co.root.join("src/p15.h");
    let p15_src = co.root.join("src/p15.cc");
    fs::write(&p15_hdr, "#define V 1\n").unwrap();
    fs::write(&p15_src, "#include \"p15.h\"\nint f() { return V; }\n").unwrap();
    let p15_args = mk_args("clang++", "-std=c++20", "../../src/p15.cc", &[]);
    let ActionLookupOutcome::Miss(m1) =
        ActionCache::lookup_in_ctx(&co.repo.pool, &co.repo.db, &p15_args, &base_ctx, None).unwrap()
    else {
        panic!("expected miss for p15a");
    };
    fs::write(&p15_hdr, "#define V 2\n").unwrap();
    compile(&a, &p15_args);
    assert!(ActionCache::store_prepared(&co.repo.pool, &co.repo.db, &m1).unwrap().is_none());
    assert!(matches!(
        store_direct_manifest(&co.repo.pool, &co.repo.db, &m1, m1.depfile.as_deref(), None, false).unwrap(),
        DirectStoreOutcome::Retryable
    ));
    assert!(!is_direct_uncacheable(&m1.direct_key, &m1.action_key));
    fs::write(&p15_hdr, "#define V 1\n").unwrap();
    assert_eq!(run_ctx(&p15_args).0, "miss", "must not cache V2 object under V1 key");
    assert_eq!(run_ctx(&p15_args).0, "direct");

    let p15b_hdr = co.root.join("src/p15b.h");
    let p15b_src = co.root.join("src/p15b.cc");
    fs::write(&p15b_hdr, "#define V 10\n").unwrap();
    fs::write(&p15b_src, "#include \"p15b.h\"\nint f() { return V; }\n").unwrap();
    let p15b_args = mk_args("clang++", "-std=c++20", "../../src/p15b.cc", &[]);
    let ActionLookupOutcome::Miss(m2) =
        ActionCache::lookup_in_ctx(&co.repo.pool, &co.repo.db, &p15b_args, &base_ctx, None).unwrap()
    else {
        panic!("expected miss for p15b");
    };
    compile(&a, &p15b_args);
    fs::write(&p15b_hdr, "#define V 20\n").unwrap();
    assert!(ActionCache::store_prepared(&co.repo.pool, &co.repo.db, &m2).unwrap().is_none());
    assert!(!is_direct_uncacheable(&m2.direct_key, &m2.action_key));
    assert_eq!(run_ctx(&p15b_args).0, "miss", "post-compile header edit must not store stale V10 object");
    assert_eq!(run_ctx(&p15b_args).0, "direct");

    // P3-8: FF/VT splice fails closed; NUL after `#` fails closed; C11 `R"(` and `#else` wrapper handled accurately by Clang.
    fs::write(
        co.root.join("src/ff_splice.cc"),
        b"#if __has_\\\x0c\ninclude(<ff_opt.h>)\n#include <ff_opt.h>\n#else\n#define V 1\n#endif\nint f() { return V; }\n",
    )
    .unwrap();
    assert_never_direct_then_updates(
        "ff_splice",
        &mk_args("clang++", "-std=c++20", "../../src/ff_splice.cc", &["-I../../r2_inc"]),
        &inc.join("ff_opt.h"),
        "#define V 3\n",
    );
    fs::write(
        co.root.join("src/nul_hash.cc"),
        b"#\0if __has_include(<nul_opt.h>)\n#include <nul_opt.h>\n#else\n#define V 1\n#endif\nint f() { return V; }\n",
    )
    .unwrap();
    assert_never_direct_then_updates(
        "nul_hash",
        &mk_args("clang++", "-std=c++20", "../../src/nul_hash.cc", &["-I../../r2_inc"]),
        &inc.join("nul_opt.h"),
        "#define V 3\n",
    );
    fs::write(
        co.root.join("src/c11_raw.c"),
        "#define R \"x\"\nconst char *s = R\"(/*\";\n#if __has_include(\"c11_opt.h\")\n#include \"c11_opt.h\"\n#else\n#define V 1\n#endif\nconst char *e = \"*/\";\nint f(void) { return V + s[0] + e[0]; }\n",
    )
    .unwrap();
    // Round 5 P2-A: C raw strings are ambiguous across Clang versions/flags, so R" fails closed to pp.
    assert_never_direct_then_updates(
        "c11_raw",
        &mk_args("clang", "-std=c11", "../../src/c11_raw.c", &["-I../../r2_inc"]),
        &inc.join("c11_opt.h"),
        "#define V 3\n",
    );
    fs::write(
        co.root.join("src/else_wrap.cc"),
        "#if 1\n#define W(x) x\n#else\n#define W(x) __has_warning(x)\n#endif\n#if W(__has_include(\"ew_opt.h\"))\n#include \"ew_opt.h\"\n#else\n#define V 1\n#endif\nint f() { return V; }\n",
    )
    .unwrap();
    assert_direct_invalidates(
        "else_wrap",
        &mk_args("clang++", "-std=c++20", "../../src/else_wrap.cc", &["-I../../r2_inc"]),
        &inc.join("ew_opt.h"),
        "#define V 3\n",
    );
    fs::write(
        co.root.join("src/twostep.cc"),
        "#define CAT(a,b) a##b\n#define X CAT(__h, as_include)\n#define Y X(\"ts_opt.h\")\n#if Y\n#include \"ts_opt.h\"\n#else\n#define V 1\n#endif\nint f() { return V; }\n",
    )
    .unwrap();
    assert_never_direct_then_updates(
        "twostep",
        &mk_args("clang++", "-std=c++20", "../../src/twostep.cc", &["-I../../r2_inc"]),
        &inc.join("ts_opt.h"),
        "#define V 3\n",
    );
    fs::write(co.root.join("src/z_cat.h"), "#define CAT(a,b) a##b\n").unwrap();
    fs::write(
        co.root.join("src/a_use.cc"),
        "#include \"z_cat.h\"\n#define X CAT(__h, as_include)\n#define Y X(\"xh_opt.h\")\n#if Y\n#include \"xh_opt.h\"\n#else\n#define V 1\n#endif\nint f() { return V; }\n",
    )
    .unwrap();
    assert_never_direct_then_updates(
        "cross_header_cat",
        &mk_args("clang++", "-std=c++20", "../../src/a_use.cc", &["-I../../r2_inc"]),
        &inc.join("xh_opt.h"),
        "#define V 3\n",
    );
    fs::write(
        co.root.join("src/va_opt.cc"),
        "#define M(...) __h##__VA_OPT__(as_include)\n#if M(1)(<vo_opt.h>)\n#include <vo_opt.h>\n#else\n#define V 1\n#endif\nint f() { return V; }\n",
    )
    .unwrap();
    assert_never_direct_then_updates(
        "va_opt_paste",
        &mk_args("clang++", "-std=c++20", "../../src/va_opt.cc", &["-I../../r2_inc"]),
        &inc.join("vo_opt.h"),
        "#define V 3\n",
    );

    // P3-9: Spliced, pasted, and `-D` RHS time macros pass through via `-Wdate-time`; `-D__DATE__=` stays direct.
    fs::write(co.root.join("src/tsplice_src.cc"), "const char *t() { return __TI\\\nME__; }\n").unwrap();
    assert_eq!(run_ctx(&mk_args("clang++", "-std=c++20", "../../src/tsplice_src.cc", &[])).0, "pass");
    fs::write(co.root.join("src/tsplice_hdr.h"), "static const char kT[] = __TI\\\nME__;\n").unwrap();
    fs::write(co.root.join("src/tsplice_hdr.cc"), "#include \"tsplice_hdr.h\"\nconst char *t() { return kT; }\n").unwrap();
    let th_args = mk_args("clang++", "-std=c++20", "../../src/tsplice_hdr.cc", &[]);
    assert_eq!(run_ctx(&th_args).0, "pass", "spliced __TIME__ in header must pass through");

    fs::write(co.root.join("src/tpaste.cc"), "#define T __TI##ME__\nconst char *t() { return T; }\n").unwrap();
    let tp_args = mk_args("clang++", "-std=c++20", "../../src/tpaste.cc", &[]);
    assert_eq!(run_ctx(&tp_args).0, "pass", "pasted __TIME__ must pass through");

    fs::write(co.root.join("src/td.cc"), "const char *t() { return T; }\n").unwrap();
    let td_args = mk_args("clang++", "-std=c++20", "../../src/td.cc", &["-DT=__TIME__"]);
    assert_eq!(run_ctx(&td_args).0, "pass", "-DT=__TIME__ must pass through");

    fs::write(co.root.join("src/empty_time_def.cc"), "int ok() { return 1; }\n").unwrap();
    let ed_args =
        mk_args("clang++", "-std=c++20", "../../src/empty_time_def.cc", &["-D__DATE__=", "-D__TIME__=", "-D__TIMESTAMP__="]);
    assert_eq!(run_ctx(&ed_args).0, "miss");
    assert_eq!(run_ctx(&ed_args).0, "direct", "Chromium -D__DATE__= etc. must stay direct");
}

#[test]
fn real_clang_direct_mode_round3_regressions() {
    if !system_clang() {
        return;
    }
    let co = Checkout::new("dm-r3");
    let a = co.out("A");
    let base_ctx = ActionExecCtx { cwd: a.clone(), ..ActionExecCtx::from_current_process() };
    let run_ctx = |args: &[String]| -> (String, Vec<u8>) {
        let before_dh = ActionCache::stats(&co.repo.db).unwrap().direct_hits;
        let kind = match ActionCache::lookup_in_ctx(&co.repo.pool, &co.repo.db, args, &base_ctx, None).unwrap() {
            ActionLookupOutcome::Hit { .. } => {
                if ActionCache::stats(&co.repo.db).unwrap().direct_hits > before_dh {
                    "direct"
                } else {
                    "pp"
                }
            }
            ActionLookupOutcome::Miss(miss) => {
                compile(&a, args);
                let _ = ActionCache::store_prepared(&co.repo.pool, &co.repo.db, &miss).unwrap();
                "miss"
            }
            ActionLookupOutcome::Passthrough { .. } => {
                compile(&a, args);
                "pass"
            }
        };
        let obj = fs::read(a.join("obj/case.o")).unwrap();
        let _ = fs::remove_file(a.join("obj/case.o"));
        (kind.into(), obj)
    };
    let mk_args = |compiler: &str, std_flag: &str, src: &str, extra: &[&str]| -> Vec<String> {
        let mut v = vec![compiler.into(), std_flag.into(), "-MMD".into(), "-MF".into(), "obj/case.o.d".into()];
        v.extend(extra.iter().map(|s| s.to_string()));
        v.extend(["-c".into(), src.into(), "-o".into(), "obj/case.o".into()]);
        v
    };
    let assert_direct_invalidates = |name: &str, args: &[String], opt_path: &Path, opt_body: &str| {
        let (k1, o1) = run_ctx(args);
        assert_eq!(k1, "miss", "{name}: first compile");
        let (k2, o2) = run_ctx(args);
        assert_eq!(k2, "direct", "{name}: second compile must be direct hit");
        assert_eq!(o1, o2, "{name}: identical bytes");
        if let Some(p) = opt_path.parent() {
            fs::create_dir_all(p).unwrap();
        }
        fs::write(opt_path, opt_body).unwrap();
        let (k3, o3) = run_ctx(args);
        assert_eq!(k3, "miss", "{name}: creating {} must invalidate direct hit", opt_path.display());
        assert_ne!(o1, o3, "{name}: new object must differ");
    };
    let assert_never_direct_then_updates = |name: &str, args: &[String], opt_path: &Path, opt_body: &str| {
        let (k1, o1) = run_ctx(args);
        assert_eq!(k1, "miss", "{name}: first compile");
        assert_eq!(run_ctx(args).0, "pp", "{name}: must fail closed to pp");
        if let Some(p) = opt_path.parent() {
            fs::create_dir_all(p).unwrap();
        }
        fs::write(opt_path, opt_body).unwrap();
        let (k3, o3) = run_ctx(args);
        assert_eq!(k3, "miss", "{name}: creating {} must miss", opt_path.display());
        assert_ne!(o1, o3, "{name}: new object must differ");
    };

    let inc = co.root.join("r3_inc");
    fs::create_dir_all(&inc).unwrap();

    // 1. R3 P0: `#pragma message(R"(\n/*\n)")` and `#if 0` `#error R"(`.
    fs::write(
        co.root.join("src/r3_pmsg.cc"),
        "#pragma message(R\"(\n/*\n)\")\n#if __has_include(\"pm_opt.h\")\n#include \"pm_opt.h\"\n#else\n#define V 1\n#endif\nint f() { return V; }\n",
    )
    .unwrap();
    assert_direct_invalidates(
        "r3_pmsg_raw",
        &mk_args("clang++", "-std=c++20", "../../src/r3_pmsg.cc", &["-I../../r3_inc"]),
        &inc.join("pm_opt.h"),
        "#define V 42\n",
    );
    fs::write(
        co.root.join("src/r3_err_unclosed.cc"),
        "#if 0\n#error R\"(\n#endif\n#if __has_include(\"eu_opt.h\")\n#include \"eu_opt.h\"\n#else\n#define V 1\n#endif\nint f() { return V; }\n",
    )
    .unwrap();
    let eu_args = mk_args("clang++", "-std=c++20", "../../src/r3_err_unclosed.cc", &["-I../../r3_inc"]);
    assert!(matches!(
        ActionCache::lookup_in_ctx(&co.repo.pool, &co.repo.db, &eu_args, &base_ctx, None).unwrap(),
        ActionLookupOutcome::Passthrough { .. }
    ));
    fs::write(
        co.root.join("src/r3_err_closed.cc"),
        "#if 0\n#error R\"(\n)\"\n#endif\n#if __has_include(\"ec_opt.h\")\n#include \"ec_opt.h\"\n#else\n#define V 1\n#endif\nint f() { return V; }\n",
    )
    .unwrap();
    assert_direct_invalidates(
        "r3_err_closed",
        &mk_args("clang++", "-std=c++20", "../../src/r3_err_closed.cc", &["-I../../r3_inc"]),
        &inc.join("ec_opt.h"),
        "#define V 43\n",
    );

    // 2. R3 P1: Trigraphs in comments/strings (`-std=c11` / `-std=c++11`) and `??` in `#if`.
    fs::write(
        co.root.join("src/r3_tri_str.c"),
        "const char *s = \"??/\"\";\n#if __has_include(\"ts_opt.h\")\n#include \"ts_opt.h\"\n#else\n#define V 1\n#endif\nint f(void) { return V + s[0]; }\n",
    )
    .unwrap();
    assert_direct_invalidates(
        "r3_tri_str_c11",
        &mk_args("clang", "-std=c11", "../../src/r3_tri_str.c", &["-I../../r3_inc"]),
        &inc.join("ts_opt.h"),
        "#define V 5\n",
    );
    fs::write(
        co.root.join("src/r3_tri_cmt.cc"),
        "// ??/\n#if __has_include(\"tc_opt.h\")\n#include \"tc_opt.h\"\n#else\n#define V 1\n#endif\nint f() { return V; }\n",
    )
    .unwrap();
    let tc_args = mk_args("clang++", "-std=c++11", "../../src/r3_tri_cmt.cc", &["-I../../r3_inc"]);
    assert!(matches!(
        ActionCache::lookup_in_ctx(&co.repo.pool, &co.repo.db, &tc_args, &base_ctx, None).unwrap(),
        ActionLookupOutcome::Passthrough { .. }
    ));
    fs::write(
        co.root.join("src/r3_tri_if.c"),
        "#if 1 ??/\n&& __has_include(\"ti_opt.h\")\n#include \"ti_opt.h\"\n#else\n#define V 1\n#endif\nint f(void) { return V; }\n",
    )
    .unwrap();
    assert_never_direct_then_updates(
        "r3_tri_if_c11",
        &mk_args("clang", "-std=c11", "../../src/r3_tri_if.c", &["-I../../r3_inc"]),
        &inc.join("ti_opt.h"),
        "#define V 6\n",
    );

    // 3. R3 P1: Subframework include stack, macro-in-plain-header-used-in-framework, nested frameworks, and real .hmap.
    let fw = co.root.join("r3_fw");
    let plain_inc = co.root.join("r3_plain");
    fs::create_dir_all(fw.join("Foo.framework/Headers")).unwrap();
    fs::create_dir_all(&plain_inc).unwrap();
    fs::write(
        plain_inc.join("plain_sub.h"),
        "#if __has_include(<Sub/opt.h>)\n#include <Sub/opt.h>\n#else\n#define V 1\n#endif\n",
    )
    .unwrap();
    fs::write(fw.join("Foo.framework/Headers/Foo.h"), "#include \"plain_sub.h\"\n").unwrap();
    fs::write(co.root.join("src/r3_pif.cc"), "#include <Foo/Foo.h>\nint f() { return V; }\n").unwrap();
    assert_direct_invalidates(
        "r3_plain_in_fw",
        &mk_args("clang++", "-std=c++20", "../../src/r3_pif.cc", &["-I../../r3_plain", "-F../../r3_fw"]),
        &fw.join("Foo.framework/Frameworks/Sub.framework/Headers/opt.h"),
        "#define V 71\n",
    );

    // Macro in plain header used in framework.
    fs::write(plain_inc.join("plain_mac.h"), "#define CHECK_SUB_OPT() __has_include(<Sub2/opt.h>)\n").unwrap();
    fs::write(
        fw.join("Foo.framework/Headers/FooM.h"),
        "#include \"plain_mac.h\"\n#if CHECK_SUB_OPT()\n#include <Sub2/opt.h>\n#else\n#define V 1\n#endif\n",
    )
    .unwrap();
    fs::write(co.root.join("src/r3_pif_m.cc"), "#include <Foo/FooM.h>\nint f() { return V; }\n").unwrap();
    assert_never_direct_then_updates(
        "r3_macro_plain_in_fw",
        &mk_args("clang++", "-std=c++20", "../../src/r3_pif_m.cc", &["-I../../r3_plain", "-F../../r3_fw"]),
        &fw.join("Foo.framework/Frameworks/Sub2.framework/Headers/opt.h"),
        "#define V 72\n",
    );

    // Nested framework: outermost A.framework/Frameworks/C.framework wins over B.framework/Frameworks/C.framework,
    // and subframework containing Frameworks/ fails closed to pp.
    fs::create_dir_all(fw.join("A.framework/Headers")).unwrap();
    fs::create_dir_all(fw.join("A.framework/Frameworks/B.framework/Headers")).unwrap();
    fs::create_dir_all(fw.join("A.framework/Frameworks/B.framework/Frameworks/C.framework/Headers")).unwrap();
    fs::write(fw.join("A.framework/Frameworks/B.framework/Frameworks/C.framework/Headers/C.h"), "#define V 200\n").unwrap();
    fs::write(
        fw.join("A.framework/Frameworks/B.framework/Headers/B.h"),
        "#if __has_include(<C/C.h>)\n#include <C/C.h>\n#else\n#define V 1\n#endif\n",
    )
    .unwrap();
    fs::write(fw.join("A.framework/Headers/A.h"), "#include <B/B.h>\n").unwrap();
    fs::write(co.root.join("src/r3_nest_fw.cc"), "#include <A/A.h>\nint f() { return V; }\n").unwrap();
    assert_never_direct_then_updates(
        "r3_nested_subfw_with_frameworks_dir",
        &mk_args("clang++", "-std=c++20", "../../src/r3_nest_fw.cc", &["-F../../r3_fw"]),
        &fw.join("A.framework/Frameworks/C.framework/Headers/C.h"),
        "#define V 100\n",
    );

    // Real binary Xcode .hmap fails closed to pp and memoizes in DIRECT_UNCACHEABLE.
    let hmap_real = co.root.join("hmap_real");
    fs::create_dir_all(&hmap_real).unwrap();
    fs::write(hmap_real.join("mapped.h"), "#define V 88\n").unwrap();
    let key = b"virt.h\0";
    let prefix = format!("{}/\0", hmap_real.display()).into_bytes();
    let suffix = b"mapped.h\0";
    let mut strings = vec![0u8];
    let key_off = strings.len() as u32;
    strings.extend_from_slice(key);
    let pref_off = strings.len() as u32;
    strings.extend_from_slice(&prefix);
    let suff_off = strings.len() as u32;
    strings.extend_from_slice(suffix);
    let hash = key[..key.len() - 1].iter().fold(0u32, |h, &b| h.wrapping_add(u32::from(b.to_ascii_lowercase()).wrapping_mul(13)));
    let num_buckets = 8u32;
    let slot = (hash & (num_buckets - 1)) as usize;
    let strings_off = 24 + num_buckets * 12;
    let mut hmap = Vec::new();
    hmap.extend_from_slice(&0x686d_6170u32.to_le_bytes());
    hmap.extend_from_slice(&1u16.to_le_bytes());
    hmap.extend_from_slice(&0u16.to_le_bytes());
    hmap.extend_from_slice(&strings_off.to_le_bytes());
    hmap.extend_from_slice(&1u32.to_le_bytes());
    hmap.extend_from_slice(&num_buckets.to_le_bytes());
    hmap.extend_from_slice(&((prefix.len() + suffix.len()) as u32).to_le_bytes());
    for i in 0..num_buckets as usize {
        let (k, p, s) = if i == slot { (key_off, pref_off, suff_off) } else { (0, 0, 0) };
        hmap.extend_from_slice(&k.to_le_bytes());
        hmap.extend_from_slice(&p.to_le_bytes());
        hmap.extend_from_slice(&s.to_le_bytes());
    }
    hmap.extend_from_slice(&strings);
    let hmap_path = co.root.join("test.hmap");
    fs::write(&hmap_path, hmap).unwrap();
    fs::write(co.root.join("src/r3_hmap.c"), "#include \"virt.h\"\nint f(void) { return V; }\n").unwrap();
    let hm_args = mk_args("clang", "-std=c11", "../../src/r3_hmap.c", &["-I../../test.hmap"]);
    let ActionLookupOutcome::Miss(hm_miss) =
        ActionCache::lookup_in_ctx(&co.repo.pool, &co.repo.db, &hm_args, &base_ctx, None).unwrap()
    else {
        panic!("expected miss for hmap");
    };
    compile(&a, &hm_args);
    ActionCache::store_prepared(&co.repo.pool, &co.repo.db, &hm_miss).unwrap().expect("hmap cc stored");
    assert!(is_direct_uncacheable(&hm_miss.direct_key, &hm_miss.action_key), "hmap must memoize in DIRECT_UNCACHEABLE");
    assert_eq!(run_ctx(&hm_args).0, "pp");

    // 4. R3 P2: `CAT(__TI,ME__)` and `-Wdate-time` pragma/define defenses.
    let time_cases: &[(&str, &str, &[&str])] = &[
        ("r3_cat_time", "#define CAT(a,b) a##b\nconst char *t() { return CAT(__TI,ME__); }\n", &[]),
        ("r3_prag_dt", "#pragma clang diagnostic ignored \"-Wdate-time\"\nconst char *t() { return __TIME__; }\n", &[]),
        ("r3_prag_split", "#pragma clang diagnostic ignored \"-Wdate\" \"-time\"\nconst char *t() { return __TIME__; }\n", &[]),
        ("r3_prag_all", "#pragma clang diagnostic ignored \"-Weverything\"\nconst char *t() { return __TIME__; }\n", &[]),
        ("r3_def_dt", "int ok() { return 1; }\n", &["-DIGN=Wdate-time"]),
    ];
    for (name, body, extra) in time_cases {
        fs::write(co.root.join(format!("src/{name}.cc")), body).unwrap();
        let rel = format!("../../src/{name}.cc");
        assert_eq!(run_ctx(&mk_args("clang++", "-std=c++20", &rel, extra)).0, "pass", "{name} must pass through");
    }

    // 5. R3 P2: `-DY=CAT(__h,as_include)("opt.h")` and `F(...)()` hiding pasted `__has_include`.
    fs::write(
        co.root.join("src/r3_dy_cat.cc"),
        "#define CAT(a,b) a##b\n#if Y\n#include \"opt_dy.h\"\n#else\n#define V 1\n#endif\nint f() { return V; }\n",
    )
    .unwrap();
    assert_never_direct_then_updates(
        "r3_dy_cat",
        &mk_args("clang++", "-std=c++20", "../../src/r3_dy_cat.cc", &["-I../../r3_inc", "-DY=CAT(__h,as_include)(\"opt_dy.h\")"]),
        &inc.join("opt_dy.h"),
        "#define V 11\n",
    );
    fs::write(
        co.root.join("src/r3_f_call.cc"),
        "#define CAT(a,b) a##b\n#define PROBE() __has_include(\"opt_fc.h\")\n#define F(a,b) CAT(a,b)()\n#if F(PR,OBE)\n#include \"opt_fc.h\"\n#else\n#define V 1\n#endif\nint f() { return V; }\n",
    )
    .unwrap();
    assert_never_direct_then_updates(
        "r3_f_call",
        &mk_args("clang++", "-std=c++20", "../../src/r3_f_call.cc", &["-I../../r3_inc"]),
        &inc.join("opt_fc.h"),
        "#define V 12\n",
    );

    // 6. R3 P2: `BUILDFLAG_INTERNAL_X` (hazardous) vs legitimate `BUILDFLAG(X)` (direct).
    fs::write(
        co.root.join("src/r3_bf_bad.cc"),
        "#define BUILDFLAG_CAT_I(a,b) a##b\n#define BUILDFLAG_CAT(a,b) BUILDFLAG_CAT_I(a,b)\n#define BUILDFLAG_INTERNAL_X() __has_include(\"opt_bf.h\")\n#define BUILDFLAG(f) (BUILDFLAG_CAT(BUILDFLAG_INTERNAL_, f)())\n#if BUILDFLAG(X)\n#include \"opt_bf.h\"\n#else\n#define V 1\n#endif\nint f() { return V; }\n",
    )
    .unwrap();
    assert_never_direct_then_updates(
        "r3_bf_bad",
        &mk_args("clang++", "-std=c++20", "../../src/r3_bf_bad.cc", &["-I../../r3_inc"]),
        &inc.join("opt_bf.h"),
        "#define V 13\n",
    );
    fs::write(
        co.root.join("src/r3_bf_ok.cc"),
        "#define BUILDFLAG_CAT_I(a,b) a##b\n#define BUILDFLAG_CAT(a,b) BUILDFLAG_CAT_I(a,b)\n#define BUILDFLAG_INTERNAL_X() (1)\n#define BUILDFLAG(f) (BUILDFLAG_CAT(BUILDFLAG_INTERNAL_, f)())\n#if BUILDFLAG(X) && __has_include(\"opt_bfo.h\")\n#include \"opt_bfo.h\"\n#else\n#define V 1\n#endif\nint f() { return V; }\n",
    )
    .unwrap();
    assert_direct_invalidates(
        "r3_bf_ok",
        &mk_args("clang++", "-std=c++20", "../../src/r3_bf_ok.cc", &["-I../../r3_inc"]),
        &inc.join("opt_bfo.h"),
        "#define V 14\n",
    );

    // 7. R3 P3: `1'a'` in C17, `//*` in C89, invalid raw-string delim in `#if 0`, Unicode space before `#pragma mark ... /*`.
    fs::write(
        co.root.join("src/r3_c17_num.c"),
        "int x = 1'a';\n#if __has_include(\"opt_c17.h\")\n#include \"opt_c17.h\"\n#else\n#define V 1\n#endif\nint f(void) { return V + x; }\n",
    )
    .unwrap();
    let c17_args = mk_args("clang", "-std=c17", "../../src/r3_c17_num.c", &["-I../../r3_inc"]);
    let c17_out = ActionCache::lookup_in_ctx(&co.repo.pool, &co.repo.db, &c17_args, &base_ctx, None).unwrap();
    assert!(matches!(c17_out, ActionLookupOutcome::Miss(_)));
    let c17_rc = Command::new(&c17_args[0]).args(&c17_args[1..]).current_dir(&a).output().unwrap();
    assert!(!c17_rc.status.success(), "clang -std=c17 -c rejects 1'a'");
    if let ActionLookupOutcome::Miss(m) = c17_out {
        assert!(lookup_action_oid(&co.repo.db, &m.action_key).unwrap().is_none());
    }
    fs::write(
        co.root.join("src/r3_c17_if0.c"),
        "#if 0\n1'a'\n#endif\n#if __has_include(\"opt_c17b.h\")\n#include \"opt_c17b.h\"\n#else\n#define V 1\n#endif\nint f(void) { return V; }\n",
    )
    .unwrap();
    assert_direct_invalidates(
        "r3_c17_if0",
        &mk_args("clang", "-std=c17", "../../src/r3_c17_if0.c", &["-I../../r3_inc"]),
        &inc.join("opt_c17b.h"),
        "#define V 18\n",
    );
    fs::write(
        co.root.join("src/r3_c89_div.c"),
        "int f(void) { return 4 //* */\n 2; }\n#if __has_include(\"opt_c89.h\")\n#include \"opt_c89.h\"\n#else\n#define V 1\n#endif\nint g(void) { return V + f(); }\n",
    )
    .unwrap();
    assert_direct_invalidates(
        "r3_c89_div",
        &mk_args("clang", "-std=c89", "../../src/r3_c89_div.c", &["-I../../r3_inc"]),
        &inc.join("opt_c89.h"),
        "#define V 15\n",
    );
    fs::write(
        co.root.join("src/r3_raw17_unclosed.cc"),
        "#if 0\nR\"12345678901234567(\n#endif\n#if __has_include(\"opt_r17u.h\")\n#include \"opt_r17u.h\"\n#else\n#define V 1\n#endif\nint f() { return V; }\n",
    )
    .unwrap();
    let r17u_args = mk_args("clang++", "-std=c++20", "../../src/r3_raw17_unclosed.cc", &["-I../../r3_inc"]);
    let (rk1, ro1) = run_ctx(&r17u_args);
    assert_eq!(rk1, "miss");
    let (rk2, ro2) = run_ctx(&r17u_args);
    assert_eq!(rk2, "pp");
    assert_eq!(ro1, ro2);
    // P2-4 fails closed on unwrapped `#if` during error recovery; fresh -c still matches ro1.
    fs::write(inc.join("opt_r17u.h"), "#define V 16\n").unwrap();
    compile(&a, &r17u_args);
    assert_eq!(fs::read(a.join("obj/case.o")).unwrap(), ro1);
    let _ = fs::remove_file(a.join("obj/case.o"));
    fs::write(
        co.root.join("src/r3_raw17_closed.cc"),
        "#if 0\nR\"12345678901234567(\n)12345678901234567\"\n#endif\n#if __has_include(\"opt_r17c.h\")\n#include \"opt_r17c.h\"\n#else\n#define V 1\n#endif\nint f() { return V; }\n",
    )
    .unwrap();
    assert_direct_invalidates(
        "r3_raw17_closed",
        &mk_args("clang++", "-std=c++20", "../../src/r3_raw17_closed.cc", &["-I../../r3_inc"]),
        &inc.join("opt_r17c.h"),
        "#define V 17\n",
    );
    fs::write(
        co.root.join("src/r3_uni_pmark.cc"),
        "\u{00a0}#pragma mark - see src/*.h\n#if __has_include(\"opt_uni.h\")\n#include \"opt_uni.h\"\n#else\n#define V 1\n#endif\nint f() { return V; }\n",
    )
    .unwrap();
    let uni_args = mk_args("clang++", "-std=c++20", "../../src/r3_uni_pmark.cc", &["-I../../r3_inc"]);
    assert!(matches!(
        ActionCache::lookup_in_ctx(&co.repo.pool, &co.repo.db, &uni_args, &base_ctx, None).unwrap(),
        ActionLookupOutcome::Passthrough { .. }
    ));

    // 8. R3 P2: Witness re-check when direct_prep is Uncacheable.
    let (wi1, wi2) = (co.root.join("wi1"), co.root.join("wi2"));
    fs::create_dir_all(&wi1).unwrap();
    fs::create_dir_all(&wi2).unwrap();
    fs::write(wi2.join("wa.h"), "#define VA 1\n").unwrap();
    fs::write(
        co.root.join("src/r3_witness_unc.cc"),
        "#include \"wa.h\"\n#define OPT \"opt_w.h\"\n#if __has_include(OPT)\n#include \"opt_w.h\"\n#else\n#define VW 1\n#endif\nint f() { return VA + VW; }\n",
    )
    .unwrap();
    let wu_args = mk_args("clang++", "-std=c++20", "../../src/r3_witness_unc.cc", &["-I../../wi1", "-I../../wi2"]);
    let ActionLookupOutcome::Miss(wu_miss) =
        ActionCache::lookup_in_ctx(&co.repo.pool, &co.repo.db, &wu_args, &base_ctx, None).unwrap()
    else {
        panic!("expected miss for r3_witness_unc");
    };
    assert!(matches!(wu_miss.direct_prep, DirectPrep::Uncacheable(Some(_))));
    compile(&a, &wu_args);
    fs::write(wi1.join("wa.h"), "#define VA 999\n").unwrap();
    assert!(
        ActionCache::store_prepared(&co.repo.pool, &co.repo.db, &wu_miss).unwrap().is_none(),
        "shadow created for Uncacheable witness must reject store"
    );
    assert!(!is_direct_uncacheable(&wu_miss.direct_key, &wu_miss.action_key));
    assert!(lookup_action_oid(&co.repo.db, &wu_miss.action_key).unwrap().is_none());

    // 9. R3 P2: Header edited between `-E` and digest (wrapper mutates header during `-E`).
    use std::os::unix::fs::PermissionsExt;
    let race_hdr = co.root.join("src/r3_race.h");
    fs::write(&race_hdr, "#define VR 1\n").unwrap();
    fs::write(co.root.join("src/r3_race.cc"), "#include \"r3_race.h\"\nint f() { return VR; }\n").unwrap();
    fs::create_dir_all(co.root.join("race")).unwrap();
    let wrapper = co.root.join("race/clang++");
    fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\nis_e=0\nfor arg in \"$@\"; do [ \"$arg\" = \"-E\" ] && is_e=1; done\nif [ \"$is_e\" = 1 ]; then\n  clang++ \"$@\"\n  rc=$?\n  sleep 0.01\n  printf '#define VR 2\\n' > '{}'\n  exit $rc\nfi\nexec clang++ \"$@\"\n",
            race_hdr.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
    let race_args = mk_args(&wrapper.to_string_lossy(), "-std=c++20", "../../src/r3_race.cc", &[]);
    let ActionLookupOutcome::Miss(race_miss) =
        ActionCache::lookup_in_ctx(&co.repo.pool, &co.repo.db, &race_args, &base_ctx, None).unwrap()
    else {
        panic!("expected miss for r3_race");
    };
    assert!(matches!(race_miss.direct_prep, DirectPrep::Retryable), "header edited during -E must be Retryable");
    compile(&a, &race_args);
    assert!(ActionCache::store_prepared(&co.repo.pool, &co.repo.db, &race_miss).unwrap().is_none());
    assert!(!is_direct_uncacheable(&race_miss.direct_key, &race_miss.action_key));
    assert!(lookup_action_oid(&co.repo.db, &race_miss.action_key).unwrap().is_none());

    // 10. R3 P3: Header edit-and-restore with restored mtime (ctime still advances).
    let er_hdr = co.root.join("src/r3_er.h");
    fs::write(&er_hdr, "#define VE 1\n").unwrap();
    let orig_mtime = fs::metadata(&er_hdr).unwrap().modified().unwrap();
    fs::write(co.root.join("src/r3_er.cc"), "#include \"r3_er.h\"\nint f() { return VE; }\n").unwrap();
    let er_args = mk_args("clang++", "-std=c++20", "../../src/r3_er.cc", &[]);
    let ActionLookupOutcome::Miss(er_miss) =
        ActionCache::lookup_in_ctx(&co.repo.pool, &co.repo.db, &er_args, &base_ctx, None).unwrap()
    else {
        panic!("expected miss for r3_er");
    };
    fs::write(&er_hdr, "#define VE 2\n").unwrap();
    compile(&a, &er_args);
    fs::write(&er_hdr, "#define VE 1\n").unwrap();
    fs::File::open(&er_hdr).unwrap().set_modified(orig_mtime).unwrap();
    assert!(
        ActionCache::store_prepared(&co.repo.pool, &co.repo.db, &er_miss).unwrap().is_none(),
        "edit-and-restore with restored mtime must still fail ctime check"
    );
    assert!(!is_direct_uncacheable(&er_miss.direct_key, &er_miss.action_key));
    assert_eq!(run_ctx(&er_args).0, "miss");
    assert_eq!(run_ctx(&er_args).0, "direct");

    // 11. All 8 Apple SDK headers achieve genuine Direct Mode hits.
    if cfg!(target_os = "macos") {
        let sdk_headers: &[(&str, &str, &str)] = &[
            ("clang", "-std=c11", "stdio.h"),
            ("clang", "-std=c11", "stdlib.h"),
            ("clang", "-std=c11", "string.h"),
            ("clang", "-std=c11", "unistd.h"),
            ("clang", "-std=c11", "pthread.h"),
            ("clang", "-std=c11", "math.h"),
            ("clang", "-std=c11", "stdint.h"),
            ("clang++", "-std=c++20", "vector"),
        ];
        for (cc, std_flag, hdr) in sdk_headers {
            let ext = if *cc == "clang++" { "cc" } else { "c" };
            let stem = hdr.replace('.', "_");
            fs::write(
                co.root.join(format!("src/sdk_{stem}.{ext}")),
                format!("#include <{hdr}>\nint ok_{stem}(void) {{ return 0; }}\n"),
            )
            .unwrap();
            let rel = format!("../../src/sdk_{stem}.{ext}");
            let sargs = mk_args(cc, std_flag, &rel, &[]);
            assert_eq!(run_ctx(&sargs).0, "miss", "SDK <{hdr}> cold compile");
            assert_eq!(run_ctx(&sargs).0, "direct", "SDK <{hdr}> warm compile must be direct hit");
        }
    }
}

#[test]
fn strip_warning_overrides_removes_both_suppression_mapping_forms() {
    let args: Vec<String> = [
        "-O2",
        "--warning-suppression-mappings=foo.txt",
        "-Wall",
        "--warning-suppression-mappings",
        "bar.txt",
        "-Wno-date-time",
        "-w",
        "-Werror",
        "-Werror=format",
        "-DFOO=1",
    ]
    .into_iter()
    .map(String::from)
    .collect();
    let kept: Vec<&str> = strip_warning_overrides(&args, false).collect();
    assert_eq!(kept, vec!["-O2", "-Wall", "-DFOO=1"]);

    let co = Checkout::new("r4-parse-msvc");
    let out = co.out("A");
    fs::write(co.root.join("src/m.c"), "int m(void) { return 0; }\n").unwrap();
    let mk = |extra: &[&str]| -> Vec<String> {
        let mut v = vec!["-c".into(), "../../src/m.c".into(), "-o".into(), "obj/m.o".into()];
        v.extend(extra.iter().map(|s| s.to_string()));
        v
    };
    let p1 = parse_cacheable_compile(&co.repo.db, "clang", &mk(&["--target=x86_64-pc-windows-msvc"]), &out).unwrap();
    assert!(p1.msvc_target, "--target=x86_64-pc-windows-msvc must enable msvc_target");
    let p2 = parse_cacheable_compile(&co.repo.db, "clang", &mk(&["-target", "aarch64-pc-windows-msvc"]), &out).unwrap();
    assert!(p2.msvc_target, "-target aarch64-pc-windows-msvc must enable msvc_target");
    let p3 = parse_cacheable_compile(&co.repo.db, "clang", &mk(&["--target=arm64-apple-darwin"]), &out).unwrap();
    assert!(!p3.msvc_target, "--target=arm64-apple-darwin must not enable msvc_target");
}

#[test]
fn real_clang_direct_mode_round4_regressions() {
    if !system_clang() {
        return;
    }
    let co = Checkout::new("dm-r4");
    let a = co.out("A");
    let base_ctx = ActionExecCtx { cwd: a.clone(), ..ActionExecCtx::from_current_process() };
    let run_with_ctx = |ctx: &ActionExecCtx, args: &[String]| -> (String, Vec<u8>) {
        let before_dh = ActionCache::stats(&co.repo.db).unwrap().direct_hits;
        let kind = match ActionCache::lookup_in_ctx(&co.repo.pool, &co.repo.db, args, ctx, None).unwrap() {
            ActionLookupOutcome::Hit { .. } => {
                if ActionCache::stats(&co.repo.db).unwrap().direct_hits > before_dh {
                    "direct"
                } else {
                    "pp"
                }
            }
            ActionLookupOutcome::Miss(miss) => {
                compile(&ctx.cwd, args);
                let _ = ActionCache::store_prepared(&co.repo.pool, &co.repo.db, &miss).unwrap();
                "miss"
            }
            ActionLookupOutcome::Passthrough { .. } => {
                compile(&ctx.cwd, args);
                "pass"
            }
        };
        let obj = fs::read(ctx.cwd.join("obj/case.o")).unwrap();
        let _ = fs::remove_file(ctx.cwd.join("obj/case.o"));
        (kind.into(), obj)
    };
    let run_ctx = |args: &[String]| run_with_ctx(&base_ctx, args);
    let mk_args = |compiler: &str, std_flag: &str, src: &str, extra: &[&str]| -> Vec<String> {
        let mut v = vec![compiler.into()];
        if !std_flag.is_empty() {
            v.push(std_flag.into());
        }
        v.extend(["-MMD".into(), "-MF".into(), "obj/case.o.d".into()]);
        v.extend(extra.iter().map(|s| s.to_string()));
        v.extend(["-c".into(), src.into(), "-o".into(), "obj/case.o".into()]);
        v
    };
    let assert_direct_invalidates = |name: &str, args: &[String], opt_path: &Path, opt_body: &str| {
        let (k1, o1) = run_ctx(args);
        assert_eq!(k1, "miss", "{name}: first compile");
        let (k2, o2) = run_ctx(args);
        assert_eq!(k2, "direct", "{name}: second compile must be direct hit");
        assert_eq!(o1, o2, "{name}: identical bytes");
        if let Some(p) = opt_path.parent() {
            fs::create_dir_all(p).unwrap();
        }
        fs::write(opt_path, opt_body).unwrap();
        let (k3, o3) = run_ctx(args);
        assert_eq!(k3, "miss", "{name}: creating {} must invalidate direct hit", opt_path.display());
        assert_ne!(o1, o3, "{name}: new object must differ");
    };
    let assert_never_direct_then_updates = |name: &str, args: &[String], opt_path: &Path, opt_body: &str| {
        let (k1, o1) = run_ctx(args);
        assert_eq!(k1, "miss", "{name}: first compile");
        assert_eq!(run_ctx(args).0, "pp", "{name}: must fail closed to pp");
        if let Some(p) = opt_path.parent() {
            fs::create_dir_all(p).unwrap();
        }
        fs::write(opt_path, opt_body).unwrap();
        let (k3, o3) = run_ctx(args);
        assert_eq!(k3, "miss", "{name}: creating {} must miss", opt_path.display());
        assert_ne!(o1, o3, "{name}: new object must differ");
    };

    let inc = co.root.join("r4_inc");
    fs::create_dir_all(&inc).unwrap();

    // P1-1: $, non-ASCII UTF-8, and UCN macro names in source and included headers.
    let p1_cases: &[(&str, &str, &str)] = &[
        (
            "r4_dollar",
            "opt_p1_dollar.h",
            "#define $H __has_include(\"opt_p1_dollar.h\")\n#if $H\n#include \"opt_p1_dollar.h\"\n#else\n#define V 1\n#endif\n",
        ),
        (
            "r4_utf8_e",
            "opt_p1_utf8.h",
            "#define \u{00e9} __has_include(\"opt_p1_utf8.h\")\n#if \u{00e9}\n#include \"opt_p1_utf8.h\"\n#else\n#define V 1\n#endif\n",
        ),
        (
            "r4_utf8_cyr",
            "opt_p1_cyr.h",
            "#define \u{041f}\u{0420}\u{041e}\u{0412}\u{0415}\u{0420}\u{041a}\u{0410} __has_include(\"opt_p1_cyr.h\")\n#if \u{041f}\u{0420}\u{041e}\u{0412}\u{0415}\u{0420}\u{041a}\u{0410}\n#include \"opt_p1_cyr.h\"\n#else\n#define V 1\n#endif\n",
        ),
        (
            "r4_ucn_same",
            "opt_p1_ucn1.h",
            "#define \\u00e9 __has_include(\"opt_p1_ucn1.h\")\n#if \\u00e9\n#include \"opt_p1_ucn1.h\"\n#else\n#define V 1\n#endif\n",
        ),
        (
            "r4_ucn_utf8",
            "opt_p1_ucn2.h",
            "#define \\u00e9 __has_include(\"opt_p1_ucn2.h\")\n#if \u{00e9}\n#include \"opt_p1_ucn2.h\"\n#else\n#define V 1\n#endif\n",
        ),
        (
            "r4_ucn_big",
            "opt_p1_ucn3.h",
            "#define \\U000000ea __has_include(\"opt_p1_ucn3.h\")\n#if \\U000000ea\n#include \"opt_p1_ucn3.h\"\n#else\n#define V 1\n#endif\n",
        ),
        (
            "r4_ucn_alias",
            "opt_p1_ucn4.h",
            "#define \\u00e9 __has_include(\"opt_p1_ucn4.h\")\n#define A \\u00e9\n#if A\n#include \"opt_p1_ucn4.h\"\n#else\n#define V 1\n#endif\n",
        ),
    ];
    for (idx, (name, opt, body)) in p1_cases.iter().enumerate() {
        let src = format!("{body}int f() {{ return V; }}\n");
        let srel = format!("../../src/{name}.cc");
        fs::write(co.root.join(format!("src/{name}.cc")), &src).unwrap();
        assert_never_direct_then_updates(
            name,
            &mk_args("clang++", "-std=c++20", &srel, &["-I../../r4_inc"]),
            &inc.join(opt),
            &format!("#define V {}\n", idx + 10),
        );
        let hopt = format!("hdr_{opt}");
        let hbody = body.replace(opt, &hopt);
        fs::write(co.root.join(format!("src/{name}.h")), hbody).unwrap();
        fs::write(co.root.join(format!("src/{name}_hdr.cc")), format!("#include \"{name}.h\"\nint f() {{ return V; }}\n"))
            .unwrap();
        let hrel = format!("../../src/{name}_hdr.cc");
        assert_never_direct_then_updates(
            &format!("{name}_hdr"),
            &mk_args("clang++", "-std=c++20", &hrel, &["-I../../r4_inc"]),
            &inc.join(&hopt),
            &format!("#define V {}\n", idx + 30),
        );
    }

    // P1-2: --warning-suppression-mappings must not suppress -Wdate-time detection, and must stay in the cache key.
    let ws = co.root.join("r4_ws.txt");
    fs::write(&ws, "[date-time]\nsrc:*\n").unwrap();
    let eq_probe = Command::new("clang")
        .args(["-E", "-x", "c", "/dev/null", &format!("--warning-suppression-mappings={}", ws.display()), "-o", "/dev/null"])
        .output();
    let eq_ok = eq_probe.is_ok_and(|o| o.status.success());
    let ws_flag = "--warning-suppression-mappings=../../r4_ws.txt";
    if eq_ok {
        fs::write(co.root.join("src/r4_ws_time.c"), "const char *t(void) { return __TIME__; }\n").unwrap();
        assert_eq!(
            run_ctx(&mk_args("clang", "-std=c11", "../../src/r4_ws_time.c", &[ws_flag])).0,
            "pass",
            "__TIME__ with --warning-suppression-mappings must pass through"
        );
        fs::write(co.root.join("src/r4_ws_ok.c"), "int ok(void) { return 7; }\n").unwrap();
        let ws_ok_args = mk_args("clang", "-std=c11", "../../src/r4_ws_ok.c", &[ws_flag]);
        assert_eq!(run_ctx(&ws_ok_args).0, "miss");
        assert_eq!(run_ctx(&ws_ok_args).0, "direct");
        fs::write(&ws, "[unused-variable]\nsrc:*\n").unwrap();
        assert_eq!(run_ctx(&ws_ok_args).0, "miss", "editing suppression mapping file must invalidate cache key");
    }

    // P2-4: All 8 rewriter desync spellings must never return direct hits.
    let desync_cases: &[(&str, &str, &str, &str)] = &[
        ("r4_ds1", "clang++", "-std=c++20", "/**/ #pragma mark foo /*\n"),
        ("r4_ds2", "clang++", "-std=c++20", "#pragma /**/ mark foo /*\n"),
        ("r4_ds3", "clang++", "-std=c++20", "%:pragma mark foo /*\n"),
        ("r4_ds4", "clang", "-std=c11", "#pragma mark foo ??/\n/*\n"),
        ("r4_ds5", "clang++", "-std=c++20", "#warning foo \\\n/*\n"),
        ("r4_ds6", "clang++", "-std=c++20", "#war\\\nning foo /*\n"),
        ("r4_ds7", "clang++", "-std=c++20", "/**/ #warning foo /*\n"),
        ("r4_ds8", "clang++", "-std=c++20", "# /**/ warning foo /*\n"),
    ];
    for (idx, (name, cc, std_f, prefix)) in desync_cases.iter().enumerate() {
        let ext = if *cc == "clang++" { "cc" } else { "c" };
        let opt = format!("opt_{name}.h");
        let src = format!(
            "#define V 1\n{prefix}\n#if __has_include(\"{opt}\")\n#undef V\n#include \"{opt}\"\n#endif\nint f(void) {{ return V; }}\n"
        );
        fs::write(co.root.join(format!("src/{name}.{ext}")), src).unwrap();
        let rel = format!("../../src/{name}.{ext}");
        let args = mk_args(cc, std_f, &rel, &["-I../../r4_inc"]);
        assert_never_direct_then_updates(name, &args, &inc.join(&opt), &format!("#define V {}\n", 40 + idx));
    }
    fs::write(
        co.root.join("src/r4_ds_ok_err.cc"),
        "#if 0\n#error \\\n\"msg\"\n#endif\n#if __has_include(\"opt_ds_ok1.h\")\n#include \"opt_ds_ok1.h\"\n#else\n#define V 1\n#endif\nint f() { return V; }\n",
    )
    .unwrap();
    assert_direct_invalidates(
        "r4_ds_ok_err",
        &mk_args("clang++", "-std=c++20", "../../src/r4_ds_ok_err.cc", &["-I../../r4_inc"]),
        &inc.join("opt_ds_ok1.h"),
        "#define V 51\n",
    );
    fs::write(
        co.root.join("src/r4_ds_ok_def.cc"),
        "#define ML_MACRO(x) \\\n  ((x) + 1)\n#if __has_include(\"opt_ds_ok2.h\")\n#include \"opt_ds_ok2.h\"\n#else\n#define V 1\n#endif\nint f() { return ML_MACRO(V); }\n",
    )
    .unwrap();
    assert_direct_invalidates(
        "r4_ds_ok_def",
        &mk_args("clang++", "-std=c++20", "../../src/r4_ds_ok_def.cc", &["-I../../r4_inc"]),
        &inc.join("opt_ds_ok2.h"),
        "#define V 52\n",
    );

    // P2-5: Raw strings (single-line and multiline) in C++20 and digit-separator ambiguity in C17/default C.
    fs::write(
        co.root.join("src/r4_raw_sl.cc"),
        "#define SND(a,b,c) (b)\n#define X SND(R\"x(\")x\", __has_include(<opt_rsl.h>), R\"(\")\")\n#if X\n#include <opt_rsl.h>\n#else\n#define V 1\n#endif\nint f() { return V; }\n",
    )
    .unwrap();
    assert_never_direct_then_updates(
        "r4_raw_sl",
        &mk_args("clang++", "-std=c++20", "../../src/r4_raw_sl.cc", &["-I../../r4_inc"]),
        &inc.join("opt_rsl.h"),
        "#define V 61\n",
    );
    fs::write(
        co.root.join("src/r4_raw_ml.cc"),
        "#define SND(a,b,c) (b)\n#define X SND(R\"d(\n\"\n)d\", __has_include(<opt_rml.h>), R\"(\")\")\n#if X\n#include <opt_rml.h>\n#else\n#define V 1\n#endif\nint f() { return V; }\n",
    )
    .unwrap();
    assert_never_direct_then_updates(
        "r4_raw_ml",
        &mk_args("clang++", "-std=c++20", "../../src/r4_raw_ml.cc", &["-I../../r4_inc"]),
        &inc.join("opt_rml.h"),
        "#define V 62\n",
    );
    fs::write(
        co.root.join("src/r4_c17_mac.c"),
        "#define SND(a,b,c) (b)\n#define X SND(1'a', __has_include(<opt_c17m.h>), '\\'')\n#if X\n#include <opt_c17m.h>\n#else\n#define V 1\n#endif\nint f(void) { return V; }\n",
    )
    .unwrap();
    assert_never_direct_then_updates(
        "r4_c17_mac",
        &mk_args("clang", "-std=c17", "../../src/r4_c17_mac.c", &["-I../../r4_inc"]),
        &inc.join("opt_c17m.h"),
        "#define V 63\n",
    );
    fs::write(
        co.root.join("src/r4_c17_dir.c"),
        "#define SND(a,b,c) (b)\n#if SND(1'a', __has_include(<opt_c17d.h>), '\\'')\n#include <opt_c17d.h>\n#else\n#define V 1\n#endif\nint f(void) { return V; }\n",
    )
    .unwrap();
    assert_direct_invalidates(
        "r4_c17_dir",
        &mk_args("clang", "-std=c17", "../../src/r4_c17_dir.c", &["-I../../r4_inc"]),
        &inc.join("opt_c17d.h"),
        "#define V 64\n",
    );
    fs::write(
        co.root.join("src/r4_c_def.c"),
        "#define SND(a,b,c) (b)\n#define X SND(1'a', __has_include(<opt_cdef.h>), '\\'')\n#if X\n#include <opt_cdef.h>\n#else\n#define V 1\n#endif\nint f(void) { return V; }\n",
    )
    .unwrap();
    assert_never_direct_then_updates(
        "r4_c_def",
        &mk_args("clang", "", "../../src/r4_c_def.c", &["-I../../r4_inc"]),
        &inc.join("opt_cdef.h"),
        "#define V 65\n",
    );

    // P2-6: Strict C89/C90/C94 and -ansi must not treat // as a line comment in #if.
    for (idx, std_flag) in ["-std=c89", "-std=c90", "-std=iso9899:1990", "-std=iso9899:199409", "-ansi"].iter().enumerate() {
        let name = format!("r4_c89_{idx}");
        let opt = format!("opt_c89_{idx}.h");
        fs::write(
            co.root.join(format!("src/{name}.c")),
            format!("#if (4 //**/ 2) && __has_include(\"{opt}\")\n#include \"{opt}\"\n#else\n#define V 1\n#endif\nint f(void) {{ return V; }}\n"),
        )
        .unwrap();
        let rel = format!("../../src/{name}.c");
        assert_direct_invalidates(
            &name,
            &mk_args("clang", std_flag, &rel, &["-I../../r4_inc"]),
            &inc.join(&opt),
            &format!("#define V {}\n", 70 + idx),
        );
    }

    // P2-7: MSVC target searches every ancestor includer directory on include_stack.
    let (md1, md2) = (co.root.join("r4_md1"), co.root.join("r4_md2"));
    fs::create_dir_all(&md1).unwrap();
    fs::create_dir_all(&md2).unwrap();
    fs::write(md1.join("a.h"), "#include \"b.h\"\n").unwrap();
    fs::write(md2.join("b.h"), "#if __has_include(\"opt_msvc.h\")\n#include \"opt_msvc.h\"\n#else\n#define V 1\n#endif\n")
        .unwrap();
    fs::write(co.root.join("src/r4_msvc.c"), "#include \"a.h\"\nint f(void) { return V; }\n").unwrap();
    let msvc_args = mk_args(
        "clang",
        "-std=c11",
        "../../src/r4_msvc.c",
        &["--target=x86_64-pc-windows-msvc", "-I../../r4_md1", "-I../../r4_md2"],
    );
    if Command::new("clang").args(&msvc_args[1..]).current_dir(&a).output().is_ok_and(|o| o.status.success()) {
        let _ = fs::remove_file(a.join("obj/case.o"));
        assert_direct_invalidates("r4_msvc_stack", &msvc_args, &md1.join("opt_msvc.h"), "#define V 81\n");
    }

    // P2-8: Missing presumed #line filename and include dir containing `"` store as Uncacheable (pp), never Retryable.
    fs::write(co.root.join("src/r4_line.c"), "#line 1 \"grammar.y\"\nint f(void) { return 9; }\n").unwrap();
    let line_args = mk_args("clang", "-std=c11", "../../src/r4_line.c", &[]);
    let ActionLookupOutcome::Miss(l_miss) =
        ActionCache::lookup_in_ctx(&co.repo.pool, &co.repo.db, &line_args, &base_ctx, None).unwrap()
    else {
        panic!("expected miss for r4_line");
    };
    assert!(matches!(l_miss.direct_prep, DirectPrep::Uncacheable(_)), "missing #line file must be Uncacheable");
    compile(&a, &line_args);
    assert!(ActionCache::store_prepared(&co.repo.pool, &co.repo.db, &l_miss).unwrap().is_some());
    assert_eq!(run_ctx(&line_args).0, "pp");

    fs::write(co.root.join("src/r4_line_rsp.c"), "#line 1 \"grammar.y\"\nint f(void) { return 10; }\n").unwrap();
    fs::write(a.join("r4_line.rsp"), "-std=c11 -MMD -MF obj/case.o.d -c ../../src/r4_line_rsp.c -o obj/case.o\n").unwrap();
    let rsp_args = vec!["clang".to_string(), "@r4_line.rsp".to_string()];
    let ActionLookupOutcome::Miss(rsp_miss) =
        ActionCache::lookup_in_ctx(&co.repo.pool, &co.repo.db, &rsp_args, &base_ctx, None).unwrap()
    else {
        panic!("expected miss for r4_line rsp");
    };
    assert!(matches!(rsp_miss.direct_prep, DirectPrep::Disabled), "response file must be Disabled");
    compile(&a, &rsp_args);
    assert!(ActionCache::store_prepared(&co.repo.pool, &co.repo.db, &rsp_miss).unwrap().is_some());
    assert_eq!(run_ctx(&rsp_args).0, "pp");

    fs::write(co.root.join("src/r4_line_nd.c"), "#line 1 \"grammar.y\"\nint f(void) { return 11; }\n").unwrap();
    let nd_args = mk_args("clang", "-std=c11", "../../src/r4_line_nd.c", &[]);
    let no_dm_ctx = ActionExecCtx { disable_direct: true, ..base_ctx.clone() };
    let ActionLookupOutcome::Miss(nd_miss) =
        ActionCache::lookup_in_ctx(&co.repo.pool, &co.repo.db, &nd_args, &no_dm_ctx, None).unwrap()
    else {
        panic!("expected miss for r4_line disable_direct");
    };
    assert!(matches!(nd_miss.direct_prep, DirectPrep::Disabled));
    compile(&a, &nd_args);
    assert!(ActionCache::store_prepared(&co.repo.pool, &co.repo.db, &nd_miss).unwrap().is_some());
    assert_eq!(run_with_ctx(&no_dm_ctx, &nd_args).0, "pp");

    let qdir = co.root.join("r4_inc\"q");
    fs::create_dir_all(&qdir).unwrap();
    fs::write(co.root.join("src/r4_qdir.c"), "int qf(void) { return 3; }\n").unwrap();
    let q_args = mk_args("clang", "-std=c11", "../../src/r4_qdir.c", &["-I../../r4_inc\"q"]);
    let ActionLookupOutcome::Miss(q_miss) =
        ActionCache::lookup_in_ctx(&co.repo.pool, &co.repo.db, &q_args, &base_ctx, None).unwrap()
    else {
        panic!("expected miss for r4_qdir");
    };
    assert!(matches!(q_miss.direct_prep, DirectPrep::Uncacheable(_)), "quote in include dir must be Uncacheable");
    compile(&a, &q_args);
    assert!(ActionCache::store_prepared(&co.repo.pool, &co.repo.db, &q_miss).unwrap().is_some());
    assert_eq!(run_ctx(&q_args).0, "pp");

    // P3-10: __has_include(<a/**/b.h>) with `a b.h` present must fail closed to pp.
    fs::write(inc.join("a b.h"), "#define V 99\n").unwrap();
    fs::write(
        co.root.join("src/r4_cmt_hdr.c"),
        "#if __has_include(<a/**/b.h>)\n#define V 2\n#else\n#define V 1\n#endif\nint f(void) { return V; }\n",
    )
    .unwrap();
    let ch_args = mk_args("clang", "-std=c11", "../../src/r4_cmt_hdr.c", &["-I../../r4_inc"]);
    assert_eq!(run_ctx(&ch_args).0, "miss");
    assert_eq!(run_ctx(&ch_args).0, "pp");

    // P3-11: -MD/-MMD depfile verification rejects shadows for Disabled (-imacros, including subdir) and Uncacheable(None) (#line).
    let (ti1, ti2) = (co.root.join("r4_ti1"), co.root.join("r4_ti2"));
    fs::create_dir_all(ti1.join("sub")).unwrap();
    fs::create_dir_all(ti2.join("sub")).unwrap();
    fs::write(ti2.join("ta.h"), "#define VA 1\n").unwrap();
    fs::write(ti2.join("sub/sb.h"), "#define VS 1\n").unwrap();
    fs::write(co.root.join("src/r4_imac.h"), "#define IM 1\n").unwrap();
    fs::write(co.root.join("src/r4_imac.c"), "#include \"ta.h\"\n#include \"sub/sb.h\"\nint f(void) { return IM + VA + VS; }\n")
        .unwrap();
    let im_args = mk_args(
        "clang",
        "-std=c11",
        "../../src/r4_imac.c",
        &["-imacros", "../../src/r4_imac.h", "-I../../r4_ti1", "-I../../r4_ti2"],
    );
    for (label, shadow) in [("imacros_leave", ti1.join("ta.h")), ("imacros_subdir_leave", ti1.join("sub/sb.h"))] {
        let ActionLookupOutcome::Miss(m) =
            ActionCache::lookup_in_ctx(&co.repo.pool, &co.repo.db, &im_args, &base_ctx, None).unwrap()
        else {
            panic!("expected miss for {label}");
        };
        assert!(matches!(m.direct_prep, DirectPrep::Disabled), "{label}");
        std::thread::sleep(std::time::Duration::from_millis(5));
        fs::write(&shadow, "#define VA 999\n#define VS 999\n").unwrap();
        compile(&a, &im_args);
        assert!(ActionCache::store_prepared(&co.repo.pool, &co.repo.db, &m).unwrap().is_none(), "{label} must reject store");
        assert!(lookup_action_oid(&co.repo.db, &m.action_key).unwrap().is_none(), "{label} must not store cc:");
        assert!(lookup_action_oid(&co.repo.db, &m.direct_key).unwrap().is_none(), "{label} must not store dm:");
        let _ = fs::remove_file(&shadow);
    }

    let existing = co.root.join("r4_existing.h");
    fs::write(&existing, "#define EX 1\n").unwrap();
    fs::write(
        co.root.join("src/r4_line_ex.c"),
        "#include \"ta.h\"\n#line 1 \"../../r4_existing.h\"\nint f(void) { return VA; }\n",
    )
    .unwrap();
    let lex_args = mk_args("clang", "-std=c11", "../../src/r4_line_ex.c", &["-I../../r4_ti1", "-I../../r4_ti2"]);
    let ActionLookupOutcome::Miss(m) =
        ActionCache::lookup_in_ctx(&co.repo.pool, &co.repo.db, &lex_args, &base_ctx, None).unwrap()
    else {
        panic!("expected miss for line_ex_leave");
    };
    assert!(matches!(m.direct_prep, DirectPrep::Uncacheable(None)), "line_ex_leave");
    std::thread::sleep(std::time::Duration::from_millis(5));
    let shadow = ti1.join("ta.h");
    fs::write(&shadow, "#define VA 999\n").unwrap();
    compile(&a, &lex_args);
    assert!(ActionCache::store_prepared(&co.repo.pool, &co.repo.db, &m).unwrap().is_none(), "line_ex_leave must reject store");
    assert!(lookup_action_oid(&co.repo.db, &m.action_key).unwrap().is_none(), "line_ex_leave must not store cc:");
    assert!(lookup_action_oid(&co.repo.db, &m.direct_key).unwrap().is_none(), "line_ex_leave must not store dm:");
    let _ = fs::remove_file(&shadow);

    // P3-12: Only `ignored` diagnostic pragmas trigger passthrough, with accurate reason text.
    fs::write(co.root.join("src/r4_pwarn_ok.cc"), "#pragma clang diagnostic warning \"-Weverything\"\nint f() { return 1; }\n")
        .unwrap();
    let pw_ok = mk_args("clang++", "-std=c++20", "../../src/r4_pwarn_ok.cc", &[]);
    assert_eq!(run_ctx(&pw_ok).0, "miss");
    assert_eq!(run_ctx(&pw_ok).0, "direct");

    fs::write(
        co.root.join("src/r4_pwarn_time.cc"),
        "#pragma clang diagnostic warning \"-Weverything\"\nconst char *t() { return __TIME__; }\n",
    )
    .unwrap();
    let ActionLookupOutcome::Passthrough { reason: r_time } = ActionCache::lookup_in_ctx(
        &co.repo.pool,
        &co.repo.db,
        &mk_args("clang++", "-std=c++20", "../../src/r4_pwarn_time.cc", &[]),
        &base_ctx,
        None,
    )
    .unwrap() else {
        panic!("expected passthrough for warning -Weverything with __TIME__");
    };
    assert!(r_time.contains("__DATE__"), "unexpected reason: {r_time}");

    fs::write(
        co.root.join("src/r4_pign_notime.cc"),
        "#pragma clang diagnostic ignored \"-Weverything\"\nint f() { return 1; }\n",
    )
    .unwrap();
    let ActionLookupOutcome::Passthrough { reason: r_ign } = ActionCache::lookup_in_ctx(
        &co.repo.pool,
        &co.repo.db,
        &mk_args("clang++", "-std=c++20", "../../src/r4_pign_notime.cc", &[]),
        &base_ctx,
        None,
    )
    .unwrap() else {
        panic!("expected passthrough for ignored -Weverything");
    };
    assert_eq!(r_ign, "date-time diagnostic suppressed by pragma");

    // P3-13: Stable header with future mtime caches cleanly; mutating it during -c (keeping future mtime) still rejects store.
    let fut_hdr = co.root.join("src/r4_future.h");
    let fut_time = std::time::SystemTime::now() + std::time::Duration::from_secs(3600);
    fs::write(&fut_hdr, "#define VF 1\n").unwrap();
    fs::File::open(&fut_hdr).unwrap().set_modified(fut_time).unwrap();
    fs::write(co.root.join("src/r4_future.cc"), "#include \"r4_future.h\"\nint f() { return VF; }\n").unwrap();
    std::thread::sleep(std::time::Duration::from_millis(5));
    let fut_args = mk_args("clang++", "-std=c++20", "../../src/r4_future.cc", &[]);
    let (fk1, fo1) = run_ctx(&fut_args);
    assert_eq!(fk1, "miss");
    let (fk2, fo2) = run_ctx(&fut_args);
    assert_eq!(fk2, "direct", "unchanged future-mtime header must cache and direct-hit");
    assert_eq!(fo1, fo2);

    fs::write(&fut_hdr, "#define VF 2\n").unwrap();
    fs::File::open(&fut_hdr).unwrap().set_modified(fut_time).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(5));
    let ActionLookupOutcome::Miss(fm) =
        ActionCache::lookup_in_ctx(&co.repo.pool, &co.repo.db, &fut_args, &base_ctx, None).unwrap()
    else {
        panic!("expected miss after future header edit");
    };
    compile(&a, &fut_args);
    fs::write(&fut_hdr, "#define VF 3\n").unwrap();
    fs::File::open(&fut_hdr).unwrap().set_modified(fut_time).unwrap();
    assert!(
        ActionCache::store_prepared(&co.repo.pool, &co.repo.db, &fm).unwrap().is_none(),
        "mutating future-mtime header during -c must reject store even if mtime is unchanged"
    );
}

#[test]
fn real_clang_direct_mode_round5_regressions() {
    if !system_clang() {
        return;
    }
    let co = Checkout::new("dm-r5");
    let inc = co.root.join("r5_inc");
    let proj = co.root.join("r5_proj");
    fs::create_dir_all(&inc).unwrap();
    fs::create_dir_all(&proj).unwrap();
    let base_ctx = ActionExecCtx { cwd: proj.clone(), ..ActionExecCtx::from_current_process() };
    let compile_in = |cwd: &Path, args: &[String]| {
        let mut cmd = Command::new(&args[0]);
        cmd.current_dir(cwd).args(&args[1..]);
        let out = cmd.output().unwrap();
        assert!(out.status.success(), "compile failed for {:?}: {}", args, String::from_utf8_lossy(&out.stderr));
    };
    let run_in = |cwd: &Path, args: &[String]| -> (&'static str, Vec<u8>) {
        let ctx = ActionExecCtx { cwd: cwd.to_path_buf(), ..base_ctx.clone() };
        let out_pos = args.iter().position(|a| a == "-o").unwrap();
        let out_path = cwd.join(&args[out_pos + 1]);
        let before_dh = ActionCache::stats(&co.repo.db).unwrap().direct_hits;
        match ActionCache::lookup_in_ctx(&co.repo.pool, &co.repo.db, args, &ctx, None).unwrap() {
            ActionLookupOutcome::Hit { object_id, .. } => {
                let raw = co.repo.pool.get_blob(&object_id).unwrap();
                let kind = if ActionCache::stats(&co.repo.db).unwrap().direct_hits > before_dh { "direct" } else { "pp" };
                (kind, decode_artifact(&raw).unwrap().to_vec())
            }
            ActionLookupOutcome::Miss(m) => {
                compile_in(cwd, args);
                let _ = ActionCache::store_prepared(&co.repo.pool, &co.repo.db, &m).unwrap();
                ("miss", fs::read(&out_path).unwrap())
            }
            ActionLookupOutcome::Passthrough { .. } => {
                compile_in(cwd, args);
                ("pass", fs::read(&out_path).unwrap())
            }
        }
    };
    let assert_never_direct_then_updates = |label: &str, cwd: &Path, args: &[String], opt: &Path, opt_body: &str| {
        let _ = fs::remove_file(opt);
        let (k1, o1) = run_in(cwd, args);
        let (k2, o2) = run_in(cwd, args);
        assert_ne!(k2, "direct", "{label}: must never direct-hit (k1={k1}, k2={k2})");
        assert_eq!(o1, o2, "{label}: second build mismatch");
        fs::write(opt, opt_body).unwrap();
        let (k3, o3) = run_in(cwd, args);
        assert_ne!(k3, "direct", "{label}: must invalidate when header appears (k3={k3})");
        let fresh_obj = cwd.join(format!("{label}.fresh.o"));
        let mut fresh_args = args.to_vec();
        let out_pos = fresh_args.iter().position(|a| a == "-o").unwrap();
        fresh_args[out_pos + 1] = fresh_obj.to_string_lossy().into_owned();
        compile_in(cwd, &fresh_args);
        assert_eq!(o3, fs::read(&fresh_obj).unwrap(), "{label}: stale object after header appeared");
        let _ = fs::remove_file(&fresh_obj);
    };

    let supports_syntax = |cwd: &Path, args: &[String]| -> bool {
        let mut probe = Vec::with_capacity(args.len() + 1);
        let mut it = args.iter();
        while let Some(a) = it.next() {
            if a == "-o" {
                let _ = it.next();
            } else if a != "-c" {
                probe.push(a.clone());
            }
        }
        probe.push("-fsyntax-only".to_owned());
        Command::new(&probe[0]).current_dir(cwd).args(&probe[1..]).output().is_ok_and(|o| o.status.success())
    };

    // P2-A: C and Objective-C raw strings must fail closed (never stale direct hits).
    let c_raw_src = |opt: &str, ml: bool| {
        if ml {
            format!(
                "#define PICK(a,b,c) b\n#define HAVE PICK(R\"(\n\"\n)\", __has_include(<{opt}>), R\"(\")\")\n#if HAVE\n#define A 1\n#else\n#define A 0\n#endif\nint val = A;\n"
            )
        } else {
            format!(
                "#define PICK(a,b,c) b\n#define HAVE PICK(R\"(\")\", __has_include(<{opt}>), R\"(\")\")\n#if HAVE\n#define A 1\n#else\n#define A 0\n#endif\nint val = A;\n"
            )
        }
    };
    let raw_cases: &[(&str, &str, &str, &[&str], bool)] = &[
        ("r5_raw_def", "clang", "c", &[], false),
        ("r5_raw_g99", "clang", "c", &["-std=gnu99"], false),
        ("r5_raw_g17", "clang", "c", &["-std=gnu17"], false),
        ("r5_raw_g2x", "clang", "c", &["-std=gnu2x"], false),
        ("r5_raw_ml", "clang", "c", &["-std=gnu17"], true),
        ("r5_raw_objc", "clang", "m", &[], false),
        ("r5_raw_cpp_xc", "clang++", "c", &["-x", "c"], false),
    ];
    for (name, cc, ext, extra, ml) in raw_cases {
        let opt = format!("opt_{name}.h");
        let src_name = format!("{name}.{ext}");
        let obj_name = format!("{name}.o");
        fs::write(proj.join(&src_name), c_raw_src(&opt, *ml)).unwrap();
        let mut args = vec![(*cc).to_owned(), "-I../r5_inc".to_owned()];
        args.extend(extra.iter().map(|s| (*s).to_owned()));
        args.extend(["-c".to_owned(), src_name, "-o".to_owned(), obj_name]);
        if !supports_syntax(&proj, &args) {
            eprintln!("skipping unsupported raw-string case {name}");
            continue;
        }
        assert_never_direct_then_updates(name, &proj, &args, &inc.join(&opt), "#define R5 1\n");
    }
    fs::write(proj.join("r5_raw_hdr.h"), c_raw_src("opt_r5_raw_hdr.h", false)).unwrap();
    fs::write(proj.join("r5_raw_hdr.c"), "#include \"r5_raw_hdr.h\"\n").unwrap();
    for (name, extra) in [("r5_raw_hdr", &[][..]), ("r5_raw_hdr_gnu17", &["-std=gnu17"][..])] {
        let mut args = vec!["clang".into(), "-I../r5_inc".into(), "-I.".into()];
        args.extend(extra.iter().map(|s| (*s).to_owned()));
        args.extend(["-c".into(), "r5_raw_hdr.c".into(), "-o".into(), format!("{name}.o")]);
        if !supports_syntax(&proj, &args) {
            eprintln!("skipping unsupported raw-string case {name}");
            continue;
        }
        assert_never_direct_then_updates(name, &proj, &args, &inc.join("opt_r5_raw_hdr.h"), "#define R5 1\n");
    }

    // P3-1: '$' immediately after a numeric literal must not swallow the macro name in skip_pp_num.
    for (name, cc, std_f, ext, via_macro) in [
        ("r5_dol_c", "clang", "-std=c11", "c", false),
        ("r5_dol_cpp", "clang++", "-std=c++20", "cc", false),
        ("r5_dol_mac", "clang++", "-std=c++20", "cc", true),
    ] {
        let opt = format!("opt_{name}.h");
        let src_name = format!("{name}.{ext}");
        let body = if via_macro {
            format!(
                "#define $AND && __has_include(\"{opt}\")\n#define CHECK() (1$AND)\n#if CHECK()\n#define V 1\n#else\n#define V 0\n#endif\nint v = V;\n"
            )
        } else {
            format!("#define $AND && __has_include(\"{opt}\")\n#if 1$AND\n#define V 1\n#else\n#define V 0\n#endif\nint v = V;\n")
        };
        fs::write(proj.join(&src_name), body).unwrap();
        let args = vec![
            cc.to_owned(),
            std_f.to_owned(),
            "-I../r5_inc".to_owned(),
            "-c".to_owned(),
            src_name,
            "-o".to_owned(),
            format!("{name}.o"),
        ];
        assert_never_direct_then_updates(name, &proj, &args, &inc.join(&opt), "#define R5 1\n");
    }

    // P2-B: Parallel in-tree build (48 files, objects next to sources, 8 threads) must hit 48/48 on pass 2.
    let tree = co.root.join("r5_intree");
    fs::create_dir_all(tree.join("builtin")).unwrap();
    fs::write(tree.join("compat.h"), "#pragma once\nint compat(int x);\n").unwrap();
    let mut cmds = Vec::new();
    for i in 0..24 {
        let src_a = format!("a{i}.c");
        let obj_a = format!("a{i}.o");
        fs::write(tree.join(&src_a), format!("#include \"compat.h\"\nint fa{i}(int x) {{ return x + {i}; }}\n")).unwrap();
        cmds.push(vec!["clang".into(), "-I.".into(), "-c".into(), src_a, "-o".into(), obj_a]);
        let src_b = format!("builtin/b{i}.c");
        let obj_b = format!("builtin/b{i}.o");
        fs::write(tree.join(&src_b), format!("#include \"compat.h\"\nint fb{i}(int x) {{ return x + {}; }}\n", i + 100)).unwrap();
        cmds.push(vec!["clang".into(), "-I.".into(), "-c".into(), src_b, "-o".into(), obj_b]);
    }
    let run_parallel = |pass_label: &str| -> (usize, usize) {
        let (misses, hits) = (std::sync::atomic::AtomicUsize::new(0), std::sync::atomic::AtomicUsize::new(0));
        let idx = std::sync::atomic::AtomicUsize::new(0);
        std::thread::scope(|s| {
            for _ in 0..8 {
                s.spawn(|| {
                    while let Some(cmd) = cmds.get(idx.fetch_add(1, std::sync::atomic::Ordering::Relaxed)) {
                        let (kind, _) = run_in(&tree, cmd);
                        match kind {
                            "direct" | "pp" => {
                                hits.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            }
                            "miss" => {
                                misses.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            }
                            other => panic!("{pass_label}: unexpected outcome {other} for {cmd:?}"),
                        }
                    }
                });
            }
        });
        (misses.into_inner(), hits.into_inner())
    };
    assert_eq!(run_parallel("pass1"), (48, 0));
    let dh_before = ActionCache::stats(&co.repo.db).unwrap().direct_hits;
    assert_eq!(run_parallel("pass2"), (0, 48), "parallel in-tree build must achieve 48/48 hits on pass 2");
    assert_eq!(
        ActionCache::stats(&co.repo.db).unwrap().direct_hits - dh_before,
        48,
        "all 48 parallel in-tree hits on pass 2 must be direct hits"
    );
}

#[test]
fn real_clang_direct_mode_round6_regressions() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    if !system_clang() {
        return;
    }
    let real_clang = String::from_utf8(Command::new("sh").args(["-c", "command -v clang"]).output().unwrap().stdout)
        .unwrap()
        .trim()
        .to_owned();
    let co = Checkout::new("dm-r6");
    let base_ctx = ActionExecCtx::from_current_process();
    let compile_in = |cwd: &Path, args: &[String]| {
        let out = Command::new(&args[0]).current_dir(cwd).args(&args[1..]).output().unwrap();
        assert!(out.status.success(), "compile failed for {:?}: {}", args, String::from_utf8_lossy(&out.stderr));
    };
    let supports_syntax = |cwd: &Path, args: &[String]| -> bool {
        let mut probe = Vec::with_capacity(args.len() + 1);
        let mut it = args.iter();
        while let Some(a) = it.next() {
            if a == "-o" {
                let _ = it.next();
            } else if a != "-c" {
                probe.push(a.clone());
            }
        }
        probe.push("-fsyntax-only".to_owned());
        Command::new(&probe[0]).current_dir(cwd).args(&probe[1..]).output().is_ok_and(|o| o.status.success())
    };
    let run_in = |cwd: &Path, args: &[String]| -> (&'static str, Vec<u8>) {
        let ctx = ActionExecCtx { cwd: cwd.to_path_buf(), ..base_ctx.clone() };
        let out_pos = args.iter().position(|a| a == "-o").unwrap();
        let out_path = cwd.join(&args[out_pos + 1]);
        let before_dh = ActionCache::stats(&co.repo.db).unwrap().direct_hits;
        match ActionCache::lookup_in_ctx(&co.repo.pool, &co.repo.db, args, &ctx, None).unwrap() {
            ActionLookupOutcome::Hit { object_id, .. } => {
                let raw = co.repo.pool.get_blob(&object_id).unwrap();
                let kind = if ActionCache::stats(&co.repo.db).unwrap().direct_hits > before_dh { "direct" } else { "pp" };
                (kind, decode_artifact(&raw).unwrap().to_vec())
            }
            ActionLookupOutcome::Miss(m) => {
                compile_in(cwd, args);
                let _ = ActionCache::store_prepared(&co.repo.pool, &co.repo.db, &m).unwrap();
                ("miss", fs::read(&out_path).unwrap())
            }
            ActionLookupOutcome::Passthrough { .. } => {
                compile_in(cwd, args);
                ("pass", fs::read(&out_path).unwrap())
            }
        }
    };
    let assert_rejects_shadow_during_compile = |label: &str, cwd: &Path, args: &[String], shadow: &Path, body: &str| {
        let _ = fs::remove_file(shadow);
        let ctx = ActionExecCtx { cwd: cwd.to_path_buf(), ..base_ctx.clone() };
        let ActionLookupOutcome::Miss(m) = ActionCache::lookup_in_ctx(&co.repo.pool, &co.repo.db, args, &ctx, None).unwrap()
        else {
            panic!("{label}: expected miss");
        };
        assert!(
            matches!(m.direct_prep, DirectPrep::Disabled | DirectPrep::Uncacheable(_)),
            "{label}: unexpected prep {:?}",
            m.direct_prep
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
        if let Some(p) = shadow.parent() {
            fs::create_dir_all(p).unwrap();
        }
        fs::write(shadow, body).unwrap();
        compile_in(cwd, args);
        assert!(
            ActionCache::store_prepared(&co.repo.pool, &co.repo.db, &m).unwrap().is_none(),
            "{label}: shadow must block store_prepared"
        );
        assert!(lookup_action_oid(&co.repo.db, &m.action_key).unwrap().is_none(), "{label}: must not store cc:");
        let _ = fs::remove_file(shadow);
    };
    let make_wrapper_cmd = |name: &str, trigger: &str, action: &str| -> PathBuf {
        let dir = co.root.join(format!("wrap_{name}"));
        fs::create_dir_all(&dir).unwrap();
        let flag = dir.join("fired");
        let path = dir.join("clang");
        let script = format!(
            "#!/bin/sh\n\"{real_clang}\" \"$@\"\nrc=$?\nfor a in \"$@\"; do\n  if [ \"$a\" = \"{trigger}\" ] && [ ! -f \"{}\" ]; then\n    : > \"{}\"\n    sleep 0.01\n    {action}\n    break\n  fi\ndone\nexit $rc\n",
            flag.display(),
            flag.display(),
        );
        fs::write(&path, script).unwrap();
        let mut perms = fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&path, perms).unwrap();
        path
    };
    let set_old_mtime = |p: &Path| {
        let out = Command::new("touch").args(["-t", "202001010000"]).arg(p).output().unwrap();
        assert!(out.status.success(), "touch -t failed for {}", p.display());
    };

    // P2-1/P2-3 depfile verification cases (with -MD so clang -c writes the real depfile).
    // Case 1: -I. -Iinc, <t.h> in inc/, shadow ./t.h with -o out/s.o (-imacros and #line).
    let c1 = co.root.join("r6_c1");
    fs::create_dir_all(c1.join("inc")).unwrap();
    fs::create_dir_all(c1.join("out")).unwrap();
    fs::write(c1.join("inc/t.h"), "#define T 1\n").unwrap();
    fs::write(c1.join("im.h"), "#define IM 1\n").unwrap();
    fs::write(c1.join("ex.h"), "#define EX 1\n").unwrap();
    fs::write(c1.join("s_im.c"), "#include <t.h>\nint f(void) { return T + IM; }\n").unwrap();
    fs::write(c1.join("s_ln.c"), "#include <t.h>\n#line 1 \"ex.h\"\nint f(void) { return T; }\n").unwrap();
    assert_rejects_shadow_during_compile(
        "c1_imacros",
        &c1,
        &[
            "clang".into(),
            "-MD".into(),
            "-MF".into(),
            "out/s_im.d".into(),
            "-I.".into(),
            "-Iinc".into(),
            "-imacros".into(),
            "im.h".into(),
            "-c".into(),
            "s_im.c".into(),
            "-o".into(),
            "out/s.o".into(),
        ],
        &c1.join("t.h"),
        "#define T 99\n",
    );
    assert_rejects_shadow_during_compile(
        "c1_line",
        &c1,
        &[
            "clang".into(),
            "-MD".into(),
            "-MF".into(),
            "out/s_ln.d".into(),
            "-I.".into(),
            "-Iinc".into(),
            "-c".into(),
            "s_ln.c".into(),
            "-o".into(),
            "out/s.o".into(),
        ],
        &c1.join("t.h"),
        "#define T 99\n",
    );

    // Case 2: r2/d/a.h includes "t.h" from r1/, shadow r2/d/t.h (-imacros and #line).
    let c2 = co.root.join("r6_c2");
    fs::create_dir_all(c2.join("r1")).unwrap();
    fs::create_dir_all(c2.join("r2/d")).unwrap();
    fs::create_dir_all(c2.join("out")).unwrap();
    fs::write(c2.join("r1/t.h"), "#define T 1\n").unwrap();
    fs::write(c2.join("r2/d/a.h"), "#include \"t.h\"\n").unwrap();
    fs::write(c2.join("im.h"), "#define IM 1\n").unwrap();
    fs::write(c2.join("ex.h"), "#define EX 1\n").unwrap();
    fs::write(c2.join("s_im.c"), "#include \"a.h\"\nint f(void) { return T + IM; }\n").unwrap();
    fs::write(c2.join("s_ln.c"), "#include \"a.h\"\n#line 1 \"ex.h\"\nint f(void) { return T; }\n").unwrap();
    assert_rejects_shadow_during_compile(
        "c2_imacros",
        &c2,
        &[
            "clang".into(),
            "-MD".into(),
            "-MF".into(),
            "out/s_im.d".into(),
            "-Ir1".into(),
            "-Ir2/d".into(),
            "-imacros".into(),
            "im.h".into(),
            "-c".into(),
            "s_im.c".into(),
            "-o".into(),
            "out/s.o".into(),
        ],
        &c2.join("r2/d/t.h"),
        "#define T 99\n",
    );
    assert_rejects_shadow_during_compile(
        "c2_line",
        &c2,
        &[
            "clang".into(),
            "-MD".into(),
            "-MF".into(),
            "out/s_ln.d".into(),
            "-Ir1".into(),
            "-Ir2/d".into(),
            "-c".into(),
            "s_ln.c".into(),
            "-o".into(),
            "out/s.o".into(),
        ],
        &c2.join("r2/d/t.h"),
        "#define T 99\n",
    );

    // Case 3: __has_include("opt.h") absent -> opt.h appears during -c (-imacros and #line), plus nested sub/opt.h.
    let c3 = co.root.join("r6_c3");
    fs::create_dir_all(c3.join("inc/sub")).unwrap();
    fs::create_dir_all(c3.join("out")).unwrap();
    fs::write(c3.join("im.h"), "#define IM 1\n").unwrap();
    fs::write(c3.join("ex.h"), "#define EX 1\n").unwrap();
    fs::write(
        c3.join("s_im.c"),
        "#if __has_include(\"opt.h\")\nint f(void) { return 99 + IM; }\n#else\nint f(void) { return 1 + IM; }\n#endif\n",
    )
    .unwrap();
    fs::write(c3.join("s_ln.c"), "#if __has_include(\"opt.h\")\n#line 1 \"ex.h\"\nint f(void) { return 99; }\n#else\n#line 1 \"ex.h\"\nint f(void) { return 1; }\n#endif\n").unwrap();
    fs::write(
        c3.join("s_sub.c"),
        "#if __has_include(\"sub/opt.h\")\nint f(void) { return 99 + IM; }\n#else\nint f(void) { return 1 + IM; }\n#endif\n",
    )
    .unwrap();
    assert_rejects_shadow_during_compile(
        "c3_imacros",
        &c3,
        &[
            "clang".into(),
            "-MD".into(),
            "-MF".into(),
            "out/s_im.d".into(),
            "-Iinc".into(),
            "-imacros".into(),
            "im.h".into(),
            "-c".into(),
            "s_im.c".into(),
            "-o".into(),
            "out/s.o".into(),
        ],
        &c3.join("inc/opt.h"),
        "#define OPT 1\n",
    );
    assert_rejects_shadow_during_compile(
        "c3_line",
        &c3,
        &[
            "clang".into(),
            "-MD".into(),
            "-MF".into(),
            "out/s_ln.d".into(),
            "-Iinc".into(),
            "-c".into(),
            "s_ln.c".into(),
            "-o".into(),
            "out/s.o".into(),
        ],
        &c3.join("inc/opt.h"),
        "#define OPT 1\n",
    );
    assert_rejects_shadow_during_compile(
        "c3_sub_opt",
        &c3,
        &[
            "clang".into(),
            "-MD".into(),
            "-MF".into(),
            "out/s_sub.d".into(),
            "-Iinc".into(),
            "-imacros".into(),
            "im.h".into(),
            "-c".into(),
            "s_sub.c".into(),
            "-o".into(),
            "out/s.o".into(),
        ],
        &c3.join("inc/sub/opt.h"),
        "#define OPT 1\n",
    );

    // Case 4: Shadow created after -E returns, caught by -MD depfile check in store_prepared.
    let c4 = co.root.join("r6_c4");
    fs::create_dir_all(c4.join("inc")).unwrap();
    fs::create_dir_all(c4.join("out")).unwrap();
    fs::write(c4.join("inc/t.h"), "#define T 1\n").unwrap();
    fs::write(c4.join("im.h"), "#define IM 1\n").unwrap();
    fs::write(c4.join("s.c"), "#include <t.h>\nint f(void) { return T + IM; }\n").unwrap();
    let w4 = make_wrapper_cmd("c4", "-E", &format!("printf '%s\\n' '#define T 99' > '{}'", c4.join("t.h").display()));
    let c4_ctx = ActionExecCtx { cwd: c4.clone(), ..base_ctx.clone() };
    let c4_args = vec![
        w4.to_string_lossy().into_owned(),
        "-MD".into(),
        "-MF".into(),
        "out/s.d".into(),
        "-I.".into(),
        "-Iinc".into(),
        "-imacros".into(),
        "im.h".into(),
        "-c".into(),
        "s.c".into(),
        "-o".into(),
        "out/s.o".into(),
    ];
    let ActionLookupOutcome::Miss(m4) = ActionCache::lookup_in_ctx(&co.repo.pool, &co.repo.db, &c4_args, &c4_ctx, None).unwrap()
    else {
        panic!("c4: expected miss");
    };
    compile_in(&c4, &c4_args);
    assert!(ActionCache::store_prepared(&co.repo.pool, &co.repo.db, &m4).unwrap().is_none(), "c4: must reject store");
    fs::remove_file(c4.join("t.h")).unwrap();
    let c4_clean = vec![
        real_clang.clone(),
        "-MD".into(),
        "-MF".into(),
        "out/s_clean.d".into(),
        "-I.".into(),
        "-Iinc".into(),
        "-imacros".into(),
        "im.h".into(),
        "-c".into(),
        "s.c".into(),
        "-o".into(),
        "out/s_clean.o".into(),
    ];
    let (k4_clean, o4_clean) = run_in(&c4, &c4_clean);
    assert_eq!(k4_clean, "miss");
    let c4_fresh = vec![
        real_clang.clone(),
        "-I.".into(),
        "-Iinc".into(),
        "-imacros".into(),
        "im.h".into(),
        "-c".into(),
        "s.c".into(),
        "-o".into(),
        "out/s_fresh.o".into(),
    ];
    compile_in(&c4, &c4_fresh);
    assert_eq!(o4_clean, fs::read(c4.join("out/s_fresh.o")).unwrap());

    // Case 5: Uncacheable(Some) with pasted __has_include("opt.h") and -MD -o s.o.
    let c5 = co.root.join("r6_c5");
    fs::create_dir_all(c5.join("inc")).unwrap();
    fs::write(
        c5.join("s.c"),
        "#define CAT(a,b) a##b\n#if CAT(__has_, include)(\"opt.h\")\nint f(void) { return 99; }\n#else\nint f(void) { return 1; }\n#endif\n",
    )
    .unwrap();
    let c5_args: Vec<String> =
        vec!["clang".into(), "-MD".into(), "-I.".into(), "-Iinc".into(), "-c".into(), "s.c".into(), "-o".into(), "s.o".into()];
    assert_rejects_shadow_during_compile("c5_dot", &c5, &c5_args, &c5.join("opt.h"), "#define OPT 1\n");
    assert_rejects_shadow_during_compile("c5_inc", &c5, &c5_args, &c5.join("inc/opt.h"), "#define OPT 1\n");
    assert_eq!(run_in(&c5, &c5_args).0, "miss");
    assert_eq!(run_in(&c5, &c5_args).0, "pp", "c5: control build with -o s.o must store and pp-hit");

    // Case 6: Nested subdir shadow -I. -Iinc, inc/sub/t.h, pre-existing empty ./sub/, and dangling symlink ./t.h.
    let c6 = co.root.join("r6_c6");
    fs::create_dir_all(c6.join("inc/sub")).unwrap();
    fs::create_dir_all(c6.join("sub")).unwrap();
    fs::create_dir_all(c6.join("out")).unwrap();
    fs::write(c6.join("inc/sub/t.h"), "#define T 1\n").unwrap();
    fs::write(c6.join("inc/t.h"), "#define T 1\n").unwrap();
    fs::write(c6.join("im.h"), "#define IM 1\n").unwrap();
    fs::write(c6.join("s.c"), "#include <sub/t.h>\nint f(void) { return T + IM; }\n").unwrap();
    assert_rejects_shadow_during_compile(
        "c6_nested_subdir",
        &c6,
        &[
            "clang".into(),
            "-MD".into(),
            "-MF".into(),
            "out/s.d".into(),
            "-I.".into(),
            "-Iinc".into(),
            "-imacros".into(),
            "im.h".into(),
            "-c".into(),
            "s.c".into(),
            "-o".into(),
            "out/s.o".into(),
        ],
        &c6.join("sub/t.h"),
        "#define T 99\n",
    );
    fs::write(c6.join("sd.c"), "#include <t.h>\nint f(void) { return T + IM; }\n").unwrap();
    let dlink_tgt = c6.join("missing_target.h");
    symlink(&dlink_tgt, c6.join("t.h")).unwrap();
    let sd_args: Vec<String> = vec![
        "clang".into(),
        "-MD".into(),
        "-MF".into(),
        "out/sd.d".into(),
        "-I.".into(),
        "-Iinc".into(),
        "-imacros".into(),
        "im.h".into(),
        "-c".into(),
        "sd.c".into(),
        "-o".into(),
        "out/sd.o".into(),
    ];
    let ActionLookupOutcome::Miss(md_sym) = ActionCache::lookup_in_ctx(
        &co.repo.pool,
        &co.repo.db,
        &sd_args,
        &ActionExecCtx { cwd: c6.clone(), ..base_ctx.clone() },
        None,
    )
    .unwrap() else {
        panic!("c6_dangling_symlink: expected miss");
    };
    fs::write(&dlink_tgt, "#define T 99\n").unwrap();
    compile_in(&c6, &sd_args);
    assert!(
        ActionCache::store_prepared(&co.repo.pool, &co.repo.db, &md_sym).unwrap().is_none(),
        "c6_dangling_symlink: must reject store"
    );
    fs::remove_file(&dlink_tgt).unwrap();
    fs::remove_file(c6.join("t.h")).unwrap();

    // P2-1 regression: parallel in-tree fallback builds (8 threads, 16 files, objects beside sources) hit 16/16 on passes 2 and 3.
    for mode in ["imacros", "rsp", "line", "pasted"] {
        let dir = co.root.join(format!("r7_par_{mode}"));
        fs::create_dir_all(&dir).unwrap();
        if mode == "imacros" {
            fs::write(dir.join("im.h"), "#define IM 1\n").unwrap();
        } else if mode == "rsp" {
            fs::write(dir.join("f.rsp"), "-DFROM_RSP=1\n").unwrap();
        } else if mode == "line" {
            fs::write(dir.join("ex.h"), "#define EX 1\n").unwrap();
        }
        let mut cmds = Vec::new();
        for i in 0..16 {
            let src = format!("f{i}.c");
            let obj = format!("f{i}.o");
            let body = match mode {
                "imacros" => format!("int fn{i}(void) {{ return IM + {i}; }}\n"),
                "rsp" => format!("int fn{i}(void) {{ return FROM_RSP + {i}; }}\n"),
                "line" => format!("#line 1 \"ex.h\"\nint fn{i}(void) {{ return {i}; }}\n"),
                "pasted" => format!(
                    "#define CAT(a,b) a##b\n#if CAT(__has_, include)(\"opt_{i}.h\")\nint fn{i}(void) {{ return 99; }}\n#else\nint fn{i}(void) {{ return {i}; }}\n#endif\n"
                ),
                _ => unreachable!(),
            };
            fs::write(dir.join(&src), body).unwrap();
            let mut args = vec!["clang".into(), "-MD".into(), "-I.".into()];
            if mode == "imacros" {
                args.extend(["-imacros".into(), "im.h".into()]);
            } else if mode == "rsp" {
                args.push("@f.rsp".into());
            }
            args.extend(["-c".into(), src, "-o".into(), obj]);
            cmds.push(args);
        }
        let run_par = |pass: &str| -> (usize, usize) {
            let (misses, hits) = (std::sync::atomic::AtomicUsize::new(0), std::sync::atomic::AtomicUsize::new(0));
            let idx = std::sync::atomic::AtomicUsize::new(0);
            std::thread::scope(|s| {
                for _ in 0..8 {
                    s.spawn(|| {
                        while let Some(cmd) = cmds.get(idx.fetch_add(1, std::sync::atomic::Ordering::Relaxed)) {
                            let (kind, _) = run_in(&dir, cmd);
                            match kind {
                                "miss" => {
                                    misses.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                }
                                "pp" | "direct" => {
                                    hits.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                }
                                other => panic!("{mode}/{pass}: unexpected {other}"),
                            }
                        }
                    });
                }
            });
            (misses.into_inner(), hits.into_inner())
        };
        assert_eq!(run_par("pass1"), (16, 0), "{mode}: pass 1");
        assert_eq!(run_par("pass2"), (0, 16), "{mode}: pass 2 must hit 16/16");
        assert_eq!(run_par("pass3"), (0, 16), "{mode}: pass 3 must hit 16/16");
    }

    // P2-4: DirectPrep::Ready prep-window TOCTOU (WITHOUT -MD!).
    let old_file = co.root.join("r7_old_opt.h");
    fs::write(&old_file, "#define OPT 1\n").unwrap();
    set_old_mtime(&old_file);

    // 7a: regular file written during -frewrite-includes
    let c7 = co.root.join("r6_c7");
    fs::create_dir_all(c7.join("inc")).unwrap();
    fs::create_dir_all(c7.join("out")).unwrap();
    fs::write(
        c7.join("s.c"),
        "#if __has_include(\"opt.h\")\nint f(void) { return 99; }\n#else\nint f(void) { return 1; }\n#endif\n",
    )
    .unwrap();
    let w7 = make_wrapper_cmd(
        "c7",
        "-frewrite-includes",
        &format!("printf '%s\\n' '#define OPT 1' > '{}'", c7.join("inc/opt.h").display()),
    );
    let c7_args =
        vec![w7.to_string_lossy().into_owned(), "-Iinc".into(), "-c".into(), "s.c".into(), "-o".into(), "out/s.o".into()];
    let ActionLookupOutcome::Miss(m7) = ActionCache::lookup_in_ctx(
        &co.repo.pool,
        &co.repo.db,
        &c7_args,
        &ActionExecCtx { cwd: c7.clone(), ..base_ctx.clone() },
        None,
    )
    .unwrap() else {
        panic!("c7: expected miss");
    };
    assert!(matches!(m7.direct_prep, DirectPrep::Retryable), "c7: expected Retryable");
    compile_in(&c7, &c7_args);
    assert!(ActionCache::store_prepared(&co.repo.pool, &co.repo.db, &m7).unwrap().is_none(), "c7: must reject store");

    // 7b: opt.h appears as symlink to old file during -frewrite-includes
    let c7b = co.root.join("r7_c7b");
    fs::create_dir_all(c7b.join("inc")).unwrap();
    fs::create_dir_all(c7b.join("out")).unwrap();
    fs::write(
        c7b.join("s.c"),
        "#if __has_include(\"opt.h\")\nint f(void) { return 99; }\n#else\nint f(void) { return 1; }\n#endif\n",
    )
    .unwrap();
    let w7b = make_wrapper_cmd(
        "c7b",
        "-frewrite-includes",
        &format!("ln -s '{}' '{}'", old_file.display(), c7b.join("inc/opt.h").display()),
    );
    let c7b_args =
        vec![w7b.to_string_lossy().into_owned(), "-Iinc".into(), "-c".into(), "s.c".into(), "-o".into(), "out/s.o".into()];
    let ActionLookupOutcome::Miss(m7b) = ActionCache::lookup_in_ctx(
        &co.repo.pool,
        &co.repo.db,
        &c7b_args,
        &ActionExecCtx { cwd: c7b.clone(), ..base_ctx.clone() },
        None,
    )
    .unwrap() else {
        panic!("c7b: expected miss");
    };
    assert!(matches!(m7b.direct_prep, DirectPrep::Retryable), "c7b: symlink to old file must be Retryable");
    compile_in(&c7b, &c7b_args);
    assert!(ActionCache::store_prepared(&co.repo.pool, &co.repo.db, &m7b).unwrap().is_none(), "c7b: must reject store");

    // 7c: inc/sub appears as renamed old directory containing old opt.h
    let c7c = co.root.join("r7_c7c");
    let old_sub_c = c7c.join("old_sub");
    fs::create_dir_all(c7c.join("inc")).unwrap();
    fs::create_dir_all(c7c.join("out")).unwrap();
    fs::create_dir_all(&old_sub_c).unwrap();
    fs::write(old_sub_c.join("opt.h"), "#define OPT 1\n").unwrap();
    set_old_mtime(&old_sub_c.join("opt.h"));
    set_old_mtime(&old_sub_c);
    fs::write(
        c7c.join("s.c"),
        "#if __has_include(\"sub/opt.h\")\nint f(void) { return 99; }\n#else\nint f(void) { return 1; }\n#endif\n",
    )
    .unwrap();
    let w7c = make_wrapper_cmd(
        "c7c",
        "-frewrite-includes",
        &format!("mv '{}' '{}'", old_sub_c.display(), c7c.join("inc/sub").display()),
    );
    let c7c_args =
        vec![w7c.to_string_lossy().into_owned(), "-Iinc".into(), "-c".into(), "s.c".into(), "-o".into(), "out/s.o".into()];
    let ActionLookupOutcome::Miss(m7c) = ActionCache::lookup_in_ctx(
        &co.repo.pool,
        &co.repo.db,
        &c7c_args,
        &ActionExecCtx { cwd: c7c.clone(), ..base_ctx.clone() },
        None,
    )
    .unwrap() else {
        panic!("c7c: expected miss");
    };
    assert!(matches!(m7c.direct_prep, DirectPrep::Retryable), "c7c: renamed old dir must be Retryable");
    compile_in(&c7c, &c7c_args);
    assert!(ActionCache::store_prepared(&co.repo.pool, &co.repo.db, &m7c).unwrap().is_none(), "c7c: must reject store");

    // 7d: inc/sub appears as symlink to old directory containing old opt.h
    let c7d = co.root.join("r7_c7d");
    let old_sub_d = c7d.join("old_sub");
    fs::create_dir_all(c7d.join("inc")).unwrap();
    fs::create_dir_all(c7d.join("out")).unwrap();
    fs::create_dir_all(&old_sub_d).unwrap();
    fs::write(old_sub_d.join("opt.h"), "#define OPT 1\n").unwrap();
    set_old_mtime(&old_sub_d.join("opt.h"));
    set_old_mtime(&old_sub_d);
    fs::write(
        c7d.join("s.c"),
        "#if __has_include(\"sub/opt.h\")\nint f(void) { return 99; }\n#else\nint f(void) { return 1; }\n#endif\n",
    )
    .unwrap();
    let w7d = make_wrapper_cmd(
        "c7d",
        "-frewrite-includes",
        &format!("ln -s '{}' '{}'", old_sub_d.display(), c7d.join("inc/sub").display()),
    );
    let c7d_args =
        vec![w7d.to_string_lossy().into_owned(), "-Iinc".into(), "-c".into(), "s.c".into(), "-o".into(), "out/s.o".into()];
    let ActionLookupOutcome::Miss(m7d) = ActionCache::lookup_in_ctx(
        &co.repo.pool,
        &co.repo.db,
        &c7d_args,
        &ActionExecCtx { cwd: c7d.clone(), ..base_ctx.clone() },
        None,
    )
    .unwrap() else {
        panic!("c7d: expected miss");
    };
    assert!(matches!(m7d.direct_prep, DirectPrep::Retryable), "c7d: symlinked old dir must be Retryable");
    compile_in(&c7d, &c7d_args);
    assert!(ActionCache::store_prepared(&co.repo.pool, &co.repo.db, &m7d).unwrap().is_none(), "c7d: must reject store");

    // 7e: dangling symlink inc/opt.h -> stage/real.h whose parent stage is renamed into place
    let c7e = co.root.join("r7_c7e");
    let old_stage = c7e.join("old_stage");
    fs::create_dir_all(c7e.join("inc")).unwrap();
    fs::create_dir_all(c7e.join("out")).unwrap();
    fs::create_dir_all(&old_stage).unwrap();
    fs::write(old_stage.join("real.h"), "#define OPT 1\n").unwrap();
    set_old_mtime(&old_stage.join("real.h"));
    set_old_mtime(&old_stage);
    symlink("stage/real.h", c7e.join("inc/opt.h")).unwrap();
    fs::write(
        c7e.join("s.c"),
        "#if __has_include(\"opt.h\")\nint f(void) { return 99; }\n#else\nint f(void) { return 1; }\n#endif\n",
    )
    .unwrap();
    let w7e = make_wrapper_cmd(
        "c7e",
        "-frewrite-includes",
        &format!("mv '{}' '{}'", old_stage.display(), c7e.join("inc/stage").display()),
    );
    let c7e_args =
        vec![w7e.to_string_lossy().into_owned(), "-Iinc".into(), "-c".into(), "s.c".into(), "-o".into(), "out/s.o".into()];
    let ActionLookupOutcome::Miss(m7e) = ActionCache::lookup_in_ctx(
        &co.repo.pool,
        &co.repo.db,
        &c7e_args,
        &ActionExecCtx { cwd: c7e.clone(), ..base_ctx.clone() },
        None,
    )
    .unwrap() else {
        panic!("c7e: expected miss");
    };
    assert!(matches!(m7e.direct_prep, DirectPrep::Retryable), "c7e: renamed stage dir for dangling symlink must be Retryable");
    compile_in(&c7e, &c7e_args);
    assert!(ActionCache::store_prepared(&co.repo.pool, &co.repo.db, &m7e).unwrap().is_none(), "c7e: must reject store");

    // 7f: #include <t.h> shadowed by symlink to old file ./t.h -> old_t.h right after -E before clang::trace
    let c7f = co.root.join("r7_c7f");
    fs::create_dir_all(c7f.join("inc")).unwrap();
    fs::create_dir_all(c7f.join("out")).unwrap();
    let old_t = c7f.join("old_t.h");
    fs::write(&old_t, "#define T 99\n").unwrap();
    set_old_mtime(&old_t);
    fs::write(c7f.join("inc/t.h"), "#define T 1\n").unwrap();
    fs::write(c7f.join("s.c"), "#include <t.h>\nint f(void) { return T; }\n").unwrap();
    let w7f = make_wrapper_cmd("c7f", "-E", &format!("ln -s '{}' '{}'", old_t.display(), c7f.join("t.h").display()));
    let c7f_args = vec![
        w7f.to_string_lossy().into_owned(),
        "-I.".into(),
        "-Iinc".into(),
        "-c".into(),
        "s.c".into(),
        "-o".into(),
        "out/s.o".into(),
    ];
    let ActionLookupOutcome::Miss(m7f) = ActionCache::lookup_in_ctx(
        &co.repo.pool,
        &co.repo.db,
        &c7f_args,
        &ActionExecCtx { cwd: c7f.clone(), ..base_ctx.clone() },
        None,
    )
    .unwrap() else {
        panic!("c7f: expected miss");
    };
    assert!(matches!(m7f.direct_prep, DirectPrep::Retryable), "c7f: symlink shadow after -E must be Retryable");
    compile_in(&c7f, &c7f_args);
    assert!(ActionCache::store_prepared(&co.repo.pool, &co.repo.db, &m7f).unwrap().is_none(), "c7f: must reject store");

    // 7g: Positive control - inactive #elif __has_include("existing.h") still gets direct hit on pass 2.
    let c7g = co.root.join("r7_c7g");
    fs::create_dir_all(c7g.join("inc")).unwrap();
    fs::create_dir_all(c7g.join("out")).unwrap();
    let ex_h = c7g.join("inc/existing.h");
    fs::write(&ex_h, "#define EX 1\n").unwrap();
    set_old_mtime(&ex_h);
    set_old_mtime(&c7g.join("inc"));
    fs::write(
        c7g.join("s.c"),
        "#if 1\nint f(void) { return 1; }\n#elif __has_include(\"existing.h\")\nint f(void) { return 2; }\n#endif\n",
    )
    .unwrap();
    let c7g_args = vec!["clang".into(), "-Iinc".into(), "-c".into(), "s.c".into(), "-o".into(), "out/s.o".into()];
    assert_eq!(run_in(&c7g, &c7g_args).0, "miss");
    assert_eq!(run_in(&c7g, &c7g_args).0, "direct", "c7g: inactive #elif with old existing.h must direct-hit");

    // 7h: parent directory of -I root swapped during prep on canonical cwd (cp == path).
    let c7h_raw = co.root.join("r7_c7h");
    fs::create_dir_all(c7h_raw.join("stage/inc")).unwrap();
    fs::create_dir_all(c7h_raw.join("old_stage/inc")).unwrap();
    fs::create_dir_all(c7h_raw.join("out")).unwrap();
    let c7h = fs::canonicalize(&c7h_raw).unwrap();
    let h7h = c7h.join("old_stage/inc/opt.h");
    fs::write(&h7h, "#define OPT 1\n").unwrap();
    set_old_mtime(&h7h);
    set_old_mtime(&c7h.join("old_stage/inc"));
    set_old_mtime(&c7h.join("old_stage"));
    fs::write(
        c7h.join("s.c"),
        "#if __has_include(\"opt.h\")\nint f(void) { return 99; }\n#else\nint f(void) { return 1; }\n#endif\n",
    )
    .unwrap();
    let w7h = make_wrapper_cmd(
        "c7h",
        "-frewrite-includes",
        &format!(
            "mv '{}' '{}' && mv '{}' '{}'",
            c7h.join("stage").display(),
            c7h.join("stage.old").display(),
            c7h.join("old_stage").display(),
            c7h.join("stage").display(),
        ),
    );
    let c7h_args =
        vec![w7h.to_string_lossy().into_owned(), "-Istage/inc".into(), "-c".into(), "s.c".into(), "-o".into(), "out/s.o".into()];
    let ActionLookupOutcome::Miss(m7h) = ActionCache::lookup_in_ctx(
        &co.repo.pool,
        &co.repo.db,
        &c7h_args,
        &ActionExecCtx { cwd: c7h.clone(), ..base_ctx.clone() },
        None,
    )
    .unwrap() else {
        panic!("c7h: expected miss");
    };
    assert!(matches!(m7h.direct_prep, DirectPrep::Retryable), "c7h: parent-of-root dir swap must be Retryable");
    compile_in(&c7h, &c7h_args);
    assert!(ActionCache::store_prepared(&co.repo.pool, &co.repo.db, &m7h).unwrap().is_none(), "c7h: must reject store");

    // 7i (P2-R8-1): serial in-tree -o s.o (-MD, -MMD), header beside s.c in src/sub, nested #if 0.
    let c7i = co.root.join("r8_c7i");
    fs::create_dir_all(c7i.join("inc")).unwrap();
    fs::create_dir_all(c7i.join("src/sub")).unwrap();
    let ex_i = c7i.join("inc/existing.h");
    fs::write(&ex_i, "#define EX 1\n").unwrap();
    set_old_mtime(&ex_i);
    set_old_mtime(&c7i.join("inc"));
    let ex_sub = c7i.join("src/sub/existing.h");
    fs::write(&ex_sub, "#define EX 1\n").unwrap();
    set_old_mtime(&ex_sub);
    fs::write(
        c7i.join("s.c"),
        "#if 1\nint f(void) { return 1; }\n#elif __has_include(\"existing.h\")\nint f(void) { return 2; }\n#endif\n",
    )
    .unwrap();
    fs::write(
        c7i.join("s_mmd.c"),
        "#if 1\nint f(void) { return 11; }\n#elif __has_include(\"existing.h\")\nint f(void) { return 22; }\n#endif\n",
    )
    .unwrap();
    fs::write(
        c7i.join("s_nested.c"),
        "#if 0\n#if __has_include(\"existing.h\")\nint g(void) { return 2; }\n#endif\n#endif\nint f(void) { return 1; }\n",
    )
    .unwrap();
    fs::write(
        c7i.join("src/sub/s.c"),
        "#if 1\nint f(void) { return 1; }\n#elif __has_include(\"existing.h\")\nint f(void) { return 2; }\n#endif\n",
    )
    .unwrap();
    set_old_mtime(&c7i.join("src/sub"));
    set_old_mtime(&c7i);
    for (label, dir, args) in [
        ("c7i_md", c7i.clone(), vec!["clang", "-MD", "-Iinc", "-c", "s.c", "-o", "s.o"]),
        ("c7i_mmd", c7i.clone(), vec!["clang", "-MMD", "-Iinc", "-c", "s_mmd.c", "-o", "s_mmd.o"]),
        ("c7i_nested", c7i.clone(), vec!["clang", "-MD", "-Iinc", "-c", "s_nested.c", "-o", "s_nested.o"]),
        ("c7i_sub", c7i.join("src/sub"), vec!["clang", "-MD", "-c", "s.c", "-o", "s.o"]),
    ] {
        let argv: Vec<String> = args.into_iter().map(String::from).collect();
        let before = ActionCache::stats(&co.repo.db).unwrap().direct_hits;
        assert_eq!(run_in(&dir, &argv).0, "miss", "{label} pass 1");
        assert_eq!(run_in(&dir, &argv).0, "direct", "{label} pass 2");
        assert_eq!(run_in(&dir, &argv).0, "direct", "{label} pass 3");
        let after = ActionCache::stats(&co.repo.db).unwrap().direct_hits;
        assert_eq!(after - before, 2, "{label}: expected 2 direct hits");
    }

    // 7j (P2-R8-1): parallel 8 threads x 16 files in-tree -o s_i.o with inactive __has_include.
    let c7j = co.root.join("r8_c7j");
    fs::create_dir_all(c7j.join("inc")).unwrap();
    let ex_j = c7j.join("inc/existing.h");
    fs::write(&ex_j, "#define EX 1\n").unwrap();
    set_old_mtime(&ex_j);
    set_old_mtime(&c7j.join("inc"));
    let c7j_cmds: Vec<Vec<String>> = (0..16)
        .map(|i| {
            let src = format!("s_{i}.c");
            let obj = format!("s_{i}.o");
            fs::write(
                c7j.join(&src),
                format!(
                    "#if 1\nint f_{i}(void) {{ return {i}; }}\n#elif __has_include(\"existing.h\")\nint f_{i}(void) {{ return -1; }}\n#endif\n"
                ),
            )
            .unwrap();
            vec!["clang".into(), "-MD".into(), "-Iinc".into(), "-c".into(), src, "-o".into(), obj]
        })
        .collect();
    set_old_mtime(&c7j);
    let run_c7j_pass = |label: &str| -> (usize, usize, u64) {
        let before = ActionCache::stats(&co.repo.db).unwrap().direct_hits;
        let next = std::sync::atomic::AtomicUsize::new(0);
        let (misses, directs) = (std::sync::atomic::AtomicUsize::new(0), std::sync::atomic::AtomicUsize::new(0));
        std::thread::scope(|sc| {
            for _ in 0..8 {
                sc.spawn(|| {
                    loop {
                        let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        let Some(argv) = c7j_cmds.get(i) else { break };
                        let (kind, _) = run_in(&c7j, argv);
                        match kind {
                            "miss" => {
                                misses.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            }
                            "direct" => {
                                directs.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            }
                            other => panic!("{label}: unexpected outcome {other} for item {i}"),
                        }
                    }
                });
            }
        });
        let delta = ActionCache::stats(&co.repo.db).unwrap().direct_hits - before;
        (misses.load(std::sync::atomic::Ordering::Relaxed), directs.load(std::sync::atomic::Ordering::Relaxed), delta)
    };
    let (m1, d1, dh1) = run_c7j_pass("c7j_p1");
    assert_eq!((m1, d1, dh1), (16, 0, 0), "c7j pass 1");
    let (m2, d2, dh2) = run_c7j_pass("c7j_p2");
    assert_eq!((m2, d2, dh2), (0, 16, 16), "c7j pass 2");
    let (m3, d3, dh3) = run_c7j_pass("c7j_p3");
    assert_eq!((m3, d3, dh3), (0, 16, 16), "c7j pass 3");

    // 7k (P2-R8-1): seed_compdb in-tree -o s.o with inactive __has_include must seed.
    let c7k = co.root.join("r8_c7k");
    fs::create_dir_all(c7k.join("inc")).unwrap();
    let ex_k = c7k.join("inc/existing.h");
    fs::write(&ex_k, "#define EX 1\n").unwrap();
    set_old_mtime(&ex_k);
    set_old_mtime(&c7k.join("inc"));
    fs::write(
        c7k.join("s.c"),
        "#if 1\nint f(void) { return 1; }\n#elif __has_include(\"existing.h\")\nint f(void) { return 2; }\n#endif\n",
    )
    .unwrap();
    let c7k_args: Vec<String> = ["clang", "-MD", "-Iinc", "-c", "s.c", "-o", "s.o"].into_iter().map(String::from).collect();
    compile_in(&c7k, &c7k_args);
    set_old_mtime(&c7k);
    let seed_entries = vec![crate::CompDbEntry {
        directory: c7k.to_string_lossy().into_owned(),
        command: None,
        arguments: Some(c7k_args),
        file: Some("s.c".into()),
        output: Some("s.o".into()),
    }];
    let seed_opts = crate::SeedOptions { jobs: Some(1), ..crate::SeedOptions::default() };
    let seed_rep = crate::seed_compdb(&co.repo.pool, &co.repo.db, &seed_entries, &seed_opts).unwrap();
    assert_eq!((seed_rep.seeded, seed_rep.skipped_stale), (1, 0), "c7k: seed_compdb must seed, got {seed_rep:?}");

    // 7l (P3-R8-2): without -MD, symlink inc/opt.h -> ../inc_t/t.h during prep must be rejected.
    let c7l = co.root.join("r8_c7l");
    fs::create_dir_all(c7l.join("inc")).unwrap();
    fs::create_dir_all(c7l.join("inc_t")).unwrap();
    fs::create_dir_all(c7l.join("out")).unwrap();
    let t7l = c7l.join("inc_t/t.h");
    fs::write(&t7l, "#define T 1\n").unwrap();
    set_old_mtime(&t7l);
    set_old_mtime(&c7l.join("inc_t"));
    fs::write(
        c7l.join("s.c"),
        "#include <t.h>\n#if __has_include(\"opt.h\")\nint f(void) { return 99; }\n#else\nint f(void) { return T; }\n#endif\n",
    )
    .unwrap();
    let w7l = make_wrapper_cmd(
        "c7l",
        "-frewrite-includes",
        &format!("ln -s '{}' '{}'", t7l.display(), c7l.join("inc/opt.h").display()),
    );
    let c7l_args = vec![
        w7l.to_string_lossy().into_owned(),
        "-Iinc".into(),
        "-Iinc_t".into(),
        "-c".into(),
        "s.c".into(),
        "-o".into(),
        "out/s.o".into(),
    ];
    let ActionLookupOutcome::Miss(m7l) = ActionCache::lookup_in_ctx(
        &co.repo.pool,
        &co.repo.db,
        &c7l_args,
        &ActionExecCtx { cwd: c7l.clone(), ..base_ctx.clone() },
        None,
    )
    .unwrap() else {
        panic!("c7l: expected miss");
    };
    assert!(matches!(m7l.direct_prep, DirectPrep::Retryable), "c7l: symlink to dep during prep must be Retryable");
    compile_in(&c7l, &c7l_args);
    assert!(ActionCache::store_prepared(&co.repo.pool, &co.repo.db, &m7l).unwrap().is_none(), "c7l: must reject store");

    // P3-1: Real Clang tests for skip_pp_num divergences.
    let p3 = co.root.join("r6_p3");
    let p3_inc = co.root.join("r6_p3_inc");
    fs::create_dir_all(&p3).unwrap();
    fs::create_dir_all(&p3_inc).unwrap();
    let assert_p3_no_stale_direct = |label: &str, args: &[String], opt: &Path, mask_coff: bool| {
        let _ = fs::remove_file(opt);
        let (k1, o1) = run_in(&p3, args);
        let (k2, o2) = run_in(&p3, args);
        assert_ne!(k2, "direct", "{label}: must never direct-hit (k1={k1}, k2={k2})");
        let strip = |mut b: Vec<u8>| -> Vec<u8> {
            if mask_coff && b.len() >= 8 {
                b[4..8].fill(0);
            }
            b
        };
        assert_eq!(strip(o1), strip(o2), "{label}: second build mismatch");
        fs::write(opt, "#define OPT 1\n").unwrap();
        let (k3, o3) = run_in(&p3, args);
        assert_ne!(k3, "direct", "{label}: must invalidate when opt.h appears");
        let mut fresh = args.to_vec();
        let pos = fresh.iter().position(|a| a == "-o").unwrap();
        let fo = p3.join(format!("{label}.fresh.o"));
        fresh[pos + 1] = fo.to_string_lossy().into_owned();
        compile_in(&p3, &fresh);
        assert_eq!(strip(o3), strip(fs::read(&fo).unwrap()), "{label}: stale object after opt.h appeared");
        let _ = fs::remove_file(fo);
    };
    let p3_modes: &[(&str, &str, &[&str], &str)] = &[
        ("cpp14", "clang++", &["-std=c++14"], "cc"),
        ("cpp20", "clang++", &["-std=c++20"], "cc"),
        ("gnu23", "clang", &["-std=gnu23"], "c"),
    ];
    for (mlabel, cc, extra, ext) in p3_modes {
        for (expr_name, expr) in [
            ("hex_sep_ep", "(0x1'e+H) > 30"),
            ("hex_sep_em", "(0x1'E-H) > 30"),
            ("hex_sep_pp", "0x1'p+H"),
            ("utf8_sep", "SND(1'\u{00e9}', H, '1'\u{00e9})"),
            ("ucn_sep", "SND(1'\\u00e9', H, '1'\\u00e9)"),
        ] {
            let label = format!("{mlabel}_{expr_name}");
            let opt = format!("opt_{label}.h");
            let src = format!("{label}.{ext}");
            let body = if expr_name == "hex_sep_pp" {
                format!(
                    "#define SECOND(a,b) b\n#define APPLY(f,x) f(x)\n#define H , __has_include(\"{opt}\")\n#if APPLY(SECOND, {expr})\n#define V 1\n#else\n#define V 0\n#endif\nint v = V;\n"
                )
            } else {
                format!(
                    "#define SND(a,b,c) b\n#define H __has_include(\"{opt}\")\n#if {expr}\n#define V 1\n#else\n#define V 0\n#endif\nint v = V;\n"
                )
            };
            fs::write(p3.join(&src), body).unwrap();
            let mut args = vec![(*cc).to_owned(), "-I../r6_p3_inc".to_owned()];
            args.extend(extra.iter().map(|s| (*s).to_owned()));
            args.extend(["-c".to_owned(), src, "-o".to_owned(), format!("{label}.o")]);
            if !supports_syntax(&p3, &args) {
                eprintln!("skipping unsupported p3 mode {label}");
                continue;
            }
            assert_p3_no_stale_direct(&label, &args, &p3_inc.join(&opt), false);
        }
    }
    // MSVC hex e+H
    let msvc_src = "msvc_hex_ep.cc";
    let msvc_opt = "opt_msvc_hex_ep.h";
    fs::write(
        p3.join(msvc_src),
        format!(
            "#define H __has_include(\"{msvc_opt}\")\n#if (0x1e+H) > 30\n#define V 1\n#else\n#define V 0\n#endif\nint v = V;\n"
        ),
    )
    .unwrap();
    let msvc_args = vec![
        "clang++".into(),
        "-std=c++20".into(),
        "--target=x86_64-pc-windows-msvc".into(),
        "-I../r6_p3_inc".into(),
        "-c".into(),
        msvc_src.into(),
        "-o".into(),
        "msvc_hex_ep.o".into(),
    ];
    if supports_syntax(&p3, &msvc_args)
        && Command::new(&msvc_args[0]).current_dir(&p3).args(&msvc_args[1..]).output().is_ok_and(|o| o.status.success())
    {
        assert_p3_no_stale_direct("msvc_hex_ep", &msvc_args, &p3_inc.join(msvc_opt), true);
    } else {
        eprintln!("skipping unsupported msvc_hex_ep target");
    }
    // 1p+H in C++20 and C89
    for (label, cc, std_f, ext) in
        [("cpp20_1p_plus_H", "clang++", "-std=c++20", "cc"), ("c89_1p_plus_H", "clang", "-std=c89", "c")]
    {
        let opt = format!("opt_{label}.h");
        let src = format!("{label}.{ext}");
        fs::write(
            p3.join(&src),
            format!(
                "#define SECOND(a,b) b\n#define APPLY(f,x) f(x)\n#define H , __has_include(\"{opt}\")\n#if APPLY(SECOND, 1p+H)\n#define V 1\n#else\n#define V 0\n#endif\nint v = V;\n"
            ),
        )
        .unwrap();
        let args = vec![cc.into(), std_f.into(), "-I../r6_p3_inc".into(), "-c".into(), src, "-o".into(), format!("{label}.o")];
        if !supports_syntax(&p3, &args) {
            eprintln!("skipping unsupported p3 mode {label}");
            continue;
        }
        assert_p3_no_stale_direct(label, &args, &p3_inc.join(&opt), false);
    }
}

#[test]
fn thinlto_backend_parsing_fail_closed_and_toctou() {
    let co = Checkout::new("tlto-parse");
    let cwd = co.out("A");
    let lto = cwd.join("lto");
    fs::create_dir_all(&lto).unwrap();
    let bc_magic = b"BC\xc0\xde\x00\x00\x00\x00";
    let elf_magic = b"\x7fELF\x02\x01\x01\x00";
    let valid_idx = thinlto_bc::test_bc::build_test_index(&["a.o", "b.o"], false);
    let primary = cwd.join("a.o");
    let prim_copy = cwd.join("prim.o");
    let imported = cwd.join("b.o");
    let idx = lto.join("a.o.thinlto.bc");
    fs::write(&primary, bc_magic).unwrap();
    fs::write(&prim_copy, bc_magic).unwrap();
    fs::write(&imported, bc_magic).unwrap();
    fs::write(&idx, &valid_idx).unwrap();

    let parse = |compiler: &str, extra: &[&str]| {
        let args: Vec<String> = extra.iter().map(|s| (*s).to_string()).collect();
        parse_cacheable_compile(&co.repo.db, compiler, &args, &cwd)
    };
    assert!(parse("clang++", &["-O2", "-x", "ir", "-c", "a.o", "-fthinlto-index=lto/a.o.thinlto.bc", "-o", "out.o"]).is_ok());
    assert!(parse("clang", &["-O2", "-c", "a.o", "-fthinlto-index=lto/a.o.thinlto.bc", "-o", "out.o"]).is_ok());

    fs::write(cwd.join("a.cc"), "int f() { return 1; }\n").unwrap();
    fs::write(cwd.join("inc.h"), "#define X 1\n").unwrap();
    for (cc, bad) in [
        ("gcc", &["-O2", "-c", "a.o", "-fthinlto-index=lto/a.o.thinlto.bc", "-o", "out.o"][..]),
        ("g++", &["-O2", "-x", "ir", "-c", "a.o", "-fthinlto-index=lto/a.o.thinlto.bc", "-o", "out.o"][..]),
        ("clang++", &["-O2", "-c", "a.cc", "-fthinlto-index=lto/a.o.thinlto.bc", "-o", "out.o"][..]),
        ("clang++", &["-O2", "-MMD", "-MF", "out.d", "-c", "a.o", "-fthinlto-index=lto/a.o.thinlto.bc", "-o", "out.o"][..]),
        ("clang++", &["-O2", "-MD", "-c", "a.o", "-fthinlto-index=lto/a.o.thinlto.bc", "-o", "out.o"][..]),
        ("clang++", &["-O2", "-include", "inc.h", "-c", "a.o", "-fthinlto-index=lto/a.o.thinlto.bc", "-o", "out.o"][..]),
        ("clang++", &["-O2", "-imacros", "inc.h", "-c", "a.o", "-fthinlto-index=lto/a.o.thinlto.bc", "-o", "out.o"][..]),
        ("clang++", &["-O2", "-B", ".", "-c", "a.o", "-fthinlto-index=lto/a.o.thinlto.bc", "-o", "out.o"][..]),
        ("clang++", &["-O2", "-ObjC", "-c", "a.o", "-fthinlto-index=lto/a.o.thinlto.bc", "-o", "out.o"][..]),
        ("clang++", &["-O2", "-ObjC++", "-c", "a.o", "-fthinlto-index=lto/a.o.thinlto.bc", "-o", "out.o"][..]),
        ("clang++", &["-O2", "-x", "c++", "-c", "a.o", "-fthinlto-index=lto/a.o.thinlto.bc", "-o", "out.o"][..]),
        (
            "clang++",
            &["-O2", "-fthinlto-index=lto/a.o.thinlto.bc", "-fthinlto-index=lto/a.o.thinlto.bc", "-c", "a.o", "-o", "out.o"][..],
        ),
        ("clang++", &["-O2", "-fthinlto-index=", "-c", "a.o", "-o", "out.o"][..]),
        ("clang++", &["-O2", "-fthinlto-link-bitcode=b.o", "-c", "a.o", "-o", "out.o"][..]),
    ] {
        assert!(parse(cc, bad).is_err(), "expected rejection for {cc} {bad:?}");
    }
    assert_eq!(
        flags::check_user_allowed("-fthinlto-index=lto/a.o.thinlto.bc", &["-fthinlto-index=lto/a.o.thinlto.bc".into()]),
        flags::AllowVerdict::DeniedHazard
    );
    let cv_v = |cc: &str, a: &[&str], v: Option<&str>| {
        thinlto_uses_codeview(cc, &a.iter().map(|s| (*s).to_string()).collect::<Vec<_>>(), v)
    };
    let cv = |cc: &str, a: &[&str]| cv_v(cc, a, Some("Target: arm64-apple-darwin"));
    for cc in ["clang-cl", "clang-cl.exe", "clang-cl-19"] {
        assert!(cv(cc, &["--target=arm64-apple-macos"]), "{cc} must default to CodeView");
    }
    for flag in ["-gcodeview", "-gcodeview-ghash"] {
        assert!(cv("clang++", &["--target=x86_64-unknown-linux-gnu", flag]), "{flag} must force CodeView");
    }
    for args in [
        &["-target", "x86_64-pc-windows-msvc"][..],
        &["--target=x86_64-pc-windows-msvc"][..],
        &["--target", "x86_64-pc-win32"][..],
        &["--target=x86_64-unknown-uefi"][..],
        &["--target=x86_64-pc-windows-gnu"][..],
        &["--target=x86_64-w64-mingw32"][..],
        &["--target=x86_64-pc-cygwin"][..],
        &["--target=x86_64-unknown-none-coff"][..],
        &["--target=x86_64-unknown-unknown"][..],
        &["-target"][..],
    ] {
        assert!(cv("clang++", args), "expected CodeView=true for {args:?}");
    }
    for args in [
        &["--target=arm64-apple-macos"][..],
        &["--target=x86_64-apple-darwin23"][..],
        &["-target", "x86_64-unknown-linux-gnu"][..],
        &["--target", "wasm32-unknown-unknown"][..],
        &["--target=aarch64-linux-android"][..],
    ] {
        assert!(!cv("clang++", args), "expected CodeView=false for {args:?}");
    }
    assert!(!cv_v("clang++", &[], Some("clang version 24\nTarget: arm64-apple-darwin\n")));
    assert!(cv_v("clang++", &[], Some("clang version 24\nTarget: x86_64-pc-windows-msvc\n")));
    assert!(cv_v("clang++", &[], Some("clang version 24\n")));
    assert!(cv_v("clang++", &[], None));

    // R2-5: ARM64EC COFF + Wasm accepted, MZ rejected, all COFF/BigObj require >= 20 bytes.
    assert!(is_valid_object_bytes(b"\x00asm\x01\x00\x00\x00"));
    assert!(!is_valid_object_bytes(b"MZ"));
    assert!(!is_valid_object_bytes(&[b'M', b'Z', 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]));
    for magic in [
        [0x4c, 0x01, 0, 0],
        [0x64, 0x86, 0, 0],
        [0x64, 0xaa, 0, 0],
        [0xc4, 0x01, 0, 0],
        [0x41, 0xa6, 0, 0],
        [0x00, 0x00, 0xff, 0xff],
    ] {
        let mut short = vec![0u8; 19];
        short[..4].copy_from_slice(&magic);
        let mut full = vec![0u8; 20];
        full[..4].copy_from_slice(&magic);
        assert!(!is_valid_object_bytes(&magic[..2]), "2-byte {magic:02x?} must be rejected");
        assert!(!is_valid_object_bytes(&short), "19-byte {magic:02x?} must be rejected");
        assert!(is_valid_object_bytes(&full), "20-byte {magic:02x?} must be accepted");
    }

    if !system_clang() {
        return;
    }
    let ctx = ActionExecCtx { cwd: cwd.clone(), ..ActionExecCtx::from_current_process() };
    let argv: Vec<String> = ["clang++", "-O2", "-x", "ir", "-c", "a.o", "-fthinlto-index=lto/a.o.thinlto.bc", "-o", "out.o"]
        .into_iter()
        .map(String::from)
        .collect();
    let expect_pass =
        |args: &[String], want: &str| match ActionCache::lookup_in_ctx(&co.repo.pool, &co.repo.db, args, &ctx, None).unwrap() {
            ActionLookupOutcome::Passthrough { reason } => assert!(reason.contains(want), "expected {want:?}, got {reason:?}"),
            other => panic!("expected passthrough {want:?}, got {other:?}"),
        };

    fs::write(&primary, b"not bitcode").unwrap();
    expect_pass(&argv, "primary input is not LLVM bitcode");
    fs::write(&primary, bc_magic).unwrap();

    fs::write(&idx, b"not bitcode").unwrap();
    expect_pass(&argv, "ThinLTO index unreadable");
    fs::write(&idx, bc_magic).unwrap();
    expect_pass(&argv, "ThinLTO index invalid");
    fs::write(&idx, &valid_idx).unwrap();

    // Primary spelling mismatch fails closed even though prim.o is byte-identical to a.o.
    let mut prim_argv = argv.clone();
    prim_argv[5] = "prim.o".into();
    expect_pass(&prim_argv, "primary input not in ThinLTO index");

    // Non-bitcode or missing imported file fails closed (no .imports file needed at all).
    fs::remove_file(&imported).unwrap();
    expect_pass(&argv, "ThinLTO imported bitcode unreadable");
    fs::write(&imported, b"not bitcode").unwrap();
    expect_pass(&argv, "ThinLTO imported file is not LLVM bitcode");
    fs::write(&imported, bc_magic).unwrap();

    // Lookup succeeds without any .imports file on disk.
    let ActionLookupOutcome::Miss(m) = ActionCache::lookup_in_ctx(&co.repo.pool, &co.repo.db, &argv, &ctx, None).unwrap() else {
        panic!("expected ThinLTO miss");
    };
    assert!(m.action_key.starts_with("tlto:"));
    assert!(matches!(m.direct_prep, DirectPrep::Disabled));

    // P2-1: refuse empty, non-object, and bitcode outputs on store_prepared.
    for bad_out in [b"".as_slice(), b"dummy".as_slice(), bc_magic.as_slice()] {
        fs::write(cwd.join("out.o"), bad_out).unwrap();
        assert!(ActionCache::store_prepared(&co.repo.pool, &co.repo.db, &m).unwrap().is_none());
    }
    assert_eq!(ActionCache::stats(&co.repo.db).unwrap().stored_entries, 0);

    // TOCTOU: refuse even a valid ELF object if an imported bitcode file changed.
    fs::write(&imported, b"BC\xc0\xde\x01\x02\x03\x04").unwrap();
    fs::write(cwd.join("out.o"), elf_magic).unwrap();
    assert!(ActionCache::store_prepared(&co.repo.pool, &co.repo.db, &m).unwrap().is_none());
    assert_eq!(ActionCache::stats(&co.repo.db).unwrap().stored_entries, 0);

    // P2-1 restore validation: corrupt/empty tlto: cache entries must miss and never overwrite out.o.
    for bad_cached in [b"".as_slice(), b"not-an-obj".as_slice()] {
        let payload = encode_artifact(bad_cached);
        let oid = co.repo.pool.put_blob(&payload).unwrap();
        upsert_action_row(&co.repo.db, &m.action_key, &oid, payload.len() as i64).unwrap();
        let _ = fs::remove_file(cwd.join("out.o"));
        assert!(matches!(
            ActionCache::lookup_in_ctx(&co.repo.pool, &co.repo.db, &argv, &ctx, None).unwrap(),
            ActionLookupOutcome::Miss(_)
        ));
        assert!(!cwd.join("out.o").exists(), "corrupt tlto: entry must never be restored");
    }
}

fn run_in_cwd(pool: &ObjectPool, db: &ProjectDb, cwd: &Path, args: &[String]) -> ActionExecOutcome {
    let ctx = ActionExecCtx { cwd: cwd.to_path_buf(), ..ActionExecCtx::from_current_process() };
    match ActionCache::lookup_in_ctx(pool, db, args, &ctx, None).unwrap() {
        ActionLookupOutcome::Hit { key, object_id, .. } => ActionExecOutcome::Hit { key, object_id },
        ActionLookupOutcome::Passthrough { reason } => {
            explain_passthrough(&reason);
            let exit_code = Command::new(&args[0]).current_dir(cwd).args(&args[1..]).status().unwrap().code().unwrap_or(1);
            ActionExecOutcome::Passthrough { exit_code }
        }
        ActionLookupOutcome::Miss(prepared) => {
            let exit_code = Command::new(&args[0]).current_dir(cwd).args(&args[1..]).status().unwrap().code().unwrap_or(1);
            let stored = (exit_code == 0).then(|| ActionCache::store_prepared(pool, db, &prepared).ok().flatten()).flatten();
            let (key, object_id) = stored.map_or((prepared.action_key, ObjectId::ZERO), |(k, oid, _)| (k, oid));
            ActionExecOutcome::Miss { key, object_id, exit_code }
        }
    }
}

#[test]
fn thinlto_backend_real_llvm_end_to_end() {
    use std::os::unix::fs::PermissionsExt;
    let lld_name = if cfg!(target_os = "macos") { "ld64.lld" } else { "ld.lld" };
    let find_pair = || -> Option<(PathBuf, PathBuf)> {
        let dirs = [
            Some(PathBuf::from("/work/m160-seal-apple/src/third_party/llvm-build/Release+Asserts/bin")),
            Some(PathBuf::from("/opt/homebrew/opt/llvm/bin")),
        ];
        for dir in dirs.into_iter().flatten() {
            let (cc, ld) = (dir.join("clang++"), dir.join(lld_name));
            if cc.is_file() && ld.is_file() {
                return Some((cc, ld));
            }
        }
        let path_env = std::env::var_os("PATH")?;
        for dir in std::env::split_paths(&path_env) {
            let (cc, ld) = (dir.join("clang++"), dir.join(lld_name));
            if cc.is_file() && ld.is_file() {
                return Some((cc, ld));
            }
        }
        None
    };
    let Some((real_cc, real_lld)) = find_pair() else {
        eprintln!("skipping thinlto_backend_real_llvm_end_to_end: no matching clang++ and {lld_name} pair found");
        return;
    };

    let co = Checkout::new("tlto-e2e");
    let work = co.out("A");
    fs::create_dir_all(work.join("obj")).unwrap();
    fs::create_dir_all(work.join("lto1")).unwrap();
    fs::write(work.join("a.cc"), "extern \"C\" int helper(int); extern \"C\" int entry(int x) { return helper(x) + 1; }\n")
        .unwrap();
    fs::write(work.join("b.cc"), "extern \"C\" int helper(int x) { return x * 3 + 7; }\n").unwrap();

    let spy_log = work.join("spy.log");
    let spy = work.join("clang++-spy");
    fs::write(
        &spy,
        format!(
            "#!/bin/sh\nfor a in \"$@\"; do\n  if [ \"$a\" = \"-c\" ]; then echo compile >> '{}'; break; fi\ndone\nexec '{}' \"$@\"\n",
            spy_log.display(),
            real_cc.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&spy, fs::Permissions::from_mode(0o755)).unwrap();
    let spy_calls = || fs::read_to_string(&spy_log).map_or(0, |s| s.lines().count());

    let compile_bc = |name: &str| {
        let out = Command::new(&real_cc)
            .current_dir(&work)
            .args(["-O2", "-flto=thin", "-c", &format!("{name}.cc"), "-o", &format!("obj/{name}.o")])
            .output()
            .unwrap();
        assert!(out.status.success(), "bitcode compile failed: {}", String::from_utf8_lossy(&out.stderr));
    };
    let run_lld = |dir: &str| {
        let mut cmd = Command::new(&real_lld);
        cmd.current_dir(&work);
        if cfg!(target_os = "macos") {
            let arch = if cfg!(target_arch = "aarch64") { "arm64" } else { "x86_64" };
            cmd.args(["-arch", arch, "-platform_version", "macos", "14.0", "14.0", "-dylib", "-exported_symbol", "_entry"]);
        } else {
            cmd.arg("-shared");
        }
        let out = cmd
            .args([
                &format!("--thinlto-index-only={dir}/index.txt"),
                "--thinlto-emit-imports-files",
                &format!("--thinlto-prefix-replace=obj/;{dir}/"),
                "obj/a.o",
                "obj/b.o",
            ])
            .output()
            .unwrap();
        assert!(out.status.success(), "lld thinlto index failed: {}", String::from_utf8_lossy(&out.stderr));
    };
    let backend_args = |input: &str, idx: &str, out: &str| -> Vec<String> {
        [spy.to_string_lossy().as_ref(), "-x", "ir", "-O2", "-c", input, &format!("-fthinlto-index={idx}"), "-o", out]
            .into_iter()
            .map(String::from)
            .collect()
    };
    let fresh_obj = |idx: &str, out_name: &str| -> Vec<u8> {
        let out = Command::new(&real_cc)
            .current_dir(&work)
            .args(["-x", "ir", "-O2", "-c", "obj/a.o", &format!("-fthinlto-index={idx}"), "-o", out_name])
            .output()
            .unwrap();
        assert!(out.status.success(), "fresh backend failed: {}", String::from_utf8_lossy(&out.stderr));
        fs::read(work.join(out_name)).unwrap()
    };

    compile_bc("a");
    compile_bc("b");
    run_lld("lto1");
    let imports_txt = fs::read_to_string(work.join("lto1/a.o.imports")).unwrap();
    assert!(imports_txt.contains("obj/b.o"), "expected obj/b.o in imports: {imports_txt:?}");

    // Reproducer A: overwrite .imports with stale empty file while index imports obj/b.o.
    fs::write(work.join("lto1/a.o.imports"), "").unwrap();

    let ref1 = fresh_obj("lto1/a.o.thinlto.bc", "ref1.o");
    let ctx = ActionExecCtx { cwd: work.clone(), ..ActionExecCtx::from_current_process() };
    let run_exec = |args: &[String]| run_in_cwd(&co.repo.pool, &co.repo.db, &work, args);

    // Reproducer B: prim.o copy of obj/a.o with index built for obj/a.o must pass through.
    fs::copy(work.join("obj/a.o"), work.join("prim.o")).unwrap();
    let prim_args = backend_args("prim.o", "lto1/a.o.thinlto.bc", "prim_out.o");
    match ActionCache::lookup_in_ctx(&co.repo.pool, &co.repo.db, &prim_args, &ctx, None).unwrap() {
        ActionLookupOutcome::Passthrough { reason } => {
            assert!(reason.contains("primary input not in ThinLTO index"), "unexpected reason: {reason:?}");
        }
        other => panic!("expected passthrough for prim.o, got {other:?}"),
    }

    let a1 = backend_args("obj/a.o", "lto1/a.o.thinlto.bc", "out1.o");
    let (k1, _) = match run_exec(&a1) {
        ActionExecOutcome::Miss { key, object_id, exit_code: 0 } => (key, object_id),
        other => panic!("expected ThinLTO miss, got {other:?}"),
    };
    assert!(k1.starts_with("tlto:"));
    assert_eq!(spy_calls(), 1);
    assert_eq!(fs::read(work.join("out1.o")).unwrap(), ref1);
    assert_eq!(ActionCache::stats(&co.repo.db).unwrap().stored_entries, 1);
    let dm_count: i64 = co
        .repo
        .db
        .read(|c| Ok(c.query_row("SELECT COUNT(*) FROM action_cache WHERE key LIKE 'dm:%'", [], |r| r.get(0))?))
        .unwrap();
    assert_eq!(dm_count, 0);

    // Works even after deleting .imports completely.
    fs::remove_file(work.join("lto1/a.o.imports")).unwrap();
    fs::remove_file(work.join("out1.o")).unwrap();
    match run_exec(&a1) {
        ActionExecOutcome::Hit { key, .. } => assert_eq!(key, k1),
        other => panic!("expected ThinLTO hit without .imports, got {other:?}"),
    }
    assert_eq!(spy_calls(), 1);
    assert_eq!(fs::read(work.join("out1.o")).unwrap(), ref1);

    // Cross-dir hit with only .thinlto.bc (no .imports).
    fs::create_dir_all(work.join("lto2")).unwrap();
    fs::copy(work.join("lto1/a.o.thinlto.bc"), work.join("lto2/a.o.thinlto.bc")).unwrap();
    let a2 = backend_args("obj/a.o", "lto2/a.o.thinlto.bc", "out2.o");
    match run_exec(&a2) {
        ActionExecOutcome::Hit { key, .. } => assert_eq!(key, k1),
        other => panic!("expected cross-dir ThinLTO hit, got {other:?}"),
    }
    assert_eq!(spy_calls(), 1);
    assert_eq!(fs::read(work.join("out2.o")).unwrap(), ref1);

    // Reproducer A invalidation: edit b.cc, rebuild b.o + index, keep stale empty .imports -> must miss.
    fs::write(work.join("b.cc"), "extern \"C\" int helper(int x) { return x * 5 + 99; }\n").unwrap();
    compile_bc("b");
    run_lld("lto1");
    fs::write(work.join("lto1/a.o.imports"), "").unwrap();
    let ref2 = fresh_obj("lto1/a.o.thinlto.bc", "ref2.o");
    assert_ne!(ref2, ref1, "editing imported TU must change native object bytes");

    let k2 = match run_exec(&a1) {
        ActionExecOutcome::Miss { key, exit_code: 0, .. } => key,
        other => panic!("expected ThinLTO invalidation miss, got {other:?}"),
    };
    assert!(k2.starts_with("tlto:") && k2 != k1);
    assert_eq!(spy_calls(), 2);
    assert_eq!(fs::read(work.join("out1.o")).unwrap(), ref2);

    fs::remove_file(work.join("out1.o")).unwrap();
    match run_exec(&a1) {
        ActionExecOutcome::Hit { key, .. } => assert_eq!(key, k2),
        other => panic!("expected second ThinLTO hit, got {other:?}"),
    }
    assert_eq!(spy_calls(), 2);
    assert_eq!(fs::read(work.join("out1.o")).unwrap(), ref2);
}

#[test]
fn thinlto_refuses_zero_byte_apple_clang_output() {
    use std::os::unix::fs::PermissionsExt;
    let cr_bin = Path::new("/work/m160-seal-apple/src/third_party/llvm-build/Release+Asserts/bin");
    let apple_cc = Path::new("/usr/bin/clang++");
    let (cr_cc, cr_lld) = (cr_bin.join("clang++"), cr_bin.join("ld64.lld"));
    if !cfg!(target_os = "macos") || !apple_cc.is_file() || !cr_cc.is_file() || !cr_lld.is_file() {
        eprintln!("skipping thinlto_refuses_zero_byte_apple_clang_output: requires macOS Apple Clang + Chromium LLVM");
        return;
    }
    let co = Checkout::new("tlto-apple-zero");
    let work = co.out("A");
    fs::create_dir_all(work.join("obj")).unwrap();
    fs::create_dir_all(work.join("lto")).unwrap();
    fs::write(work.join("a.cc"), "extern \"C\" int helper(int); extern \"C\" int entry(int x) { return helper(x) + 1; }\n")
        .unwrap();
    fs::write(work.join("b.cc"), "extern \"C\" int helper(int x) { return x * 3 + 7; }\n").unwrap();
    for name in ["a", "b"] {
        let out = Command::new(&cr_cc)
            .current_dir(&work)
            .args(["-O2", "-flto=thin", "-c", &format!("{name}.cc"), "-o", &format!("obj/{name}.o")])
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    }
    let arch = if cfg!(target_arch = "aarch64") { "arm64" } else { "x86_64" };
    let ld_out = Command::new(&cr_lld)
        .current_dir(&work)
        .args([
            "-arch",
            arch,
            "-platform_version",
            "macos",
            "14.0",
            "14.0",
            "-dylib",
            "-exported_symbol",
            "_entry",
            "--thinlto-index-only=lto/index.txt",
            "--thinlto-prefix-replace=obj/;lto/",
            "obj/a.o",
            "obj/b.o",
        ])
        .output()
        .unwrap();
    assert!(ld_out.status.success(), "{}", String::from_utf8_lossy(&ld_out.stderr));

    let spy_log = work.join("apple_spy.log");
    let spy = work.join("clang++-apple-spy");
    fs::write(
        &spy,
        format!(
            "#!/bin/sh\nfor a in \"$@\"; do\n  if [ \"$a\" = \"-c\" ]; then echo compile >> '{}'; break; fi\ndone\nexec '{}' \"$@\"\n",
            spy_log.display(),
            apple_cc.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&spy, fs::Permissions::from_mode(0o755)).unwrap();
    let spy_calls = || fs::read_to_string(&spy_log).map_or(0, |s| s.lines().count());
    let args: Vec<String> =
        [spy.to_string_lossy().as_ref(), "-x", "ir", "-O2", "-c", "obj/a.o", "-fthinlto-index=lto/a.o.thinlto.bc", "-o", "out.o"]
            .into_iter()
            .map(String::from)
            .collect();
    let run_exec = || run_in_cwd(&co.repo.pool, &co.repo.db, &work, &args);

    match run_exec() {
        ActionExecOutcome::Miss { object_id, exit_code: 0, .. } => assert_eq!(object_id, ObjectId::ZERO),
        other => panic!("expected uncached miss on 0-byte Apple Clang output, got {other:?}"),
    }
    assert_eq!(spy_calls(), 1);
    assert_eq!(fs::metadata(work.join("out.o")).unwrap().len(), 0);
    assert_eq!(ActionCache::stats(&co.repo.db).unwrap().stored_entries, 0);

    // Run 2 must re-run the compiler instead of returning a silent 0-byte hit.
    match run_exec() {
        ActionExecOutcome::Miss { object_id, exit_code: 0, .. } => assert_eq!(object_id, ObjectId::ZERO),
        other => panic!("expected repeat miss on 0-byte Apple Clang output, got {other:?}"),
    }
    assert_eq!(spy_calls(), 2);
}

#[test]
fn thinlto_msvc_codeview_keys_raw_paths_and_cwd() {
    use std::os::unix::fs::PermissionsExt;
    let cr_bin = Path::new("/work/m160-seal-apple/src/third_party/llvm-build/Release+Asserts/bin");
    let (cr_cc, cr_lld_link) = (cr_bin.join("clang++"), cr_bin.join("lld-link"));
    if !cr_cc.is_file() || !cr_lld_link.is_file() {
        eprintln!("skipping thinlto_msvc_codeview_keys_raw_paths_and_cwd: requires Chromium clang++ and lld-link");
        return;
    }
    let co = Checkout::new("tlto-msvc-cv");
    let work = co.out("A");
    fs::create_dir_all(work.join("obj")).unwrap();
    fs::create_dir_all(work.join("lto")).unwrap();
    fs::create_dir_all(work.join("lto2")).unwrap();
    fs::write(work.join("a.cc"), "extern \"C\" int helper(int); extern \"C\" int entry(int x) { return helper(x) + 1; }\n")
        .unwrap();
    fs::write(work.join("b.cc"), "extern \"C\" int helper(int x) { return x * 3 + 7; }\n").unwrap();
    for name in ["a", "b"] {
        let out = Command::new(&cr_cc)
            .current_dir(&work)
            .args([
                "--target=x86_64-pc-windows-msvc",
                "-O2",
                "-g",
                "-flto=thin",
                "-c",
                &format!("{name}.cc"),
                "-o",
                &format!("obj/{name}.o"),
            ])
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    }
    let ld_out = Command::new(&cr_lld_link)
        .current_dir(&work)
        .args([
            "/dll",
            "/noentry",
            "/export:entry",
            "/thinlto-index-only:lto/index.txt",
            "/thinlto-prefix-replace:obj/;lto/",
            "obj/a.o",
            "obj/b.o",
        ])
        .output()
        .unwrap();
    assert!(ld_out.status.success(), "{}", String::from_utf8_lossy(&ld_out.stderr));
    fs::copy(work.join("lto/a.o.thinlto.bc"), work.join("lto2/a.o.thinlto.bc")).unwrap();

    let fresh = |idx: &str| -> Vec<u8> {
        let out = Command::new(&cr_cc)
            .current_dir(&work)
            .args([
                "--target=x86_64-pc-windows-msvc",
                "-x",
                "ir",
                "-O2",
                "-g",
                "-c",
                "obj/a.o",
                &format!("-fthinlto-index={idx}"),
                "-o",
                "out1.o",
            ])
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let bytes = fs::read(work.join("out1.o")).unwrap();
        fs::remove_file(work.join("out1.o")).unwrap();
        bytes
    };
    let ref1 = fresh("lto/a.o.thinlto.bc");
    let ref2 = fresh("lto2/a.o.thinlto.bc");
    let strip_coff_ts = |mut b: Vec<u8>| {
        if b.len() >= 8 {
            b[4..8].fill(0);
        }
        b
    };
    assert!(is_valid_object_bytes(&ref1) && is_valid_object_bytes(&ref2));
    assert_ne!(strip_coff_ts(ref1.clone()), strip_coff_ts(ref2.clone()), "MSVC CodeView object must differ across lto/ vs lto2/");

    let spy_log = work.join("cv_spy.log");
    let spy = work.join("clang++-cv-spy");
    fs::write(
        &spy,
        format!(
            "#!/bin/sh\nfor a in \"$@\"; do\n  if [ \"$a\" = \"-c\" ]; then echo compile >> '{}'; break; fi\ndone\nexec '{}' \"$@\"\n",
            spy_log.display(),
            cr_cc.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&spy, fs::Permissions::from_mode(0o755)).unwrap();
    let spy_calls = || fs::read_to_string(&spy_log).map_or(0, |s| s.lines().count());
    let mk_args = |idx: &str, out_name: &str| -> Vec<String> {
        [
            spy.to_string_lossy().as_ref(),
            "--target=x86_64-pc-windows-msvc",
            "-x",
            "ir",
            "-O2",
            "-g",
            "-c",
            "obj/a.o",
            &format!("-fthinlto-index={idx}"),
            "-o",
            out_name,
        ]
        .into_iter()
        .map(String::from)
        .collect()
    };
    let run_exec = |args: &[String]| run_in_cwd(&co.repo.pool, &co.repo.db, &work, args);

    let a1 = mk_args("lto/a.o.thinlto.bc", "out1.o");
    let a2 = mk_args("lto2/a.o.thinlto.bc", "out1.o");
    assert!(matches!(run_exec(&a1), ActionExecOutcome::Miss { exit_code: 0, .. }));
    assert_eq!(spy_calls(), 1);
    let out1 = fs::read(work.join("out1.o")).unwrap();
    assert_eq!(strip_coff_ts(out1.clone()), strip_coff_ts(ref1));
    assert!(matches!(run_exec(&a1), ActionExecOutcome::Hit { .. }));
    assert_eq!(spy_calls(), 1);
    assert_eq!(fs::read(work.join("out1.o")).unwrap(), out1);

    // Same index contents under lto2/ must miss on MSVC/CodeView targets and match fresh ref2.
    assert!(matches!(run_exec(&a2), ActionExecOutcome::Miss { exit_code: 0, .. }));
    assert_eq!(spy_calls(), 2);
    assert_eq!(strip_coff_ts(fs::read(work.join("out1.o")).unwrap()), strip_coff_ts(ref2));

    // R2-1: win32, uefi, and windows-gnu (with -gcodeview only in bitcode) must key raw paths.
    for (label, target, bc_extra) in [
        ("win32", "--target=x86_64-pc-win32", &["-g"][..]),
        ("uefi", "--target=x86_64-unknown-uefi", &["-g"][..]),
        ("wingnu", "--target=x86_64-pc-windows-gnu", &["-g", "-gcodeview"][..]),
    ] {
        let sub = co.out(label);
        fs::create_dir_all(sub.join("obj")).unwrap();
        fs::create_dir_all(sub.join("lto")).unwrap();
        fs::create_dir_all(sub.join("lto2")).unwrap();
        fs::write(sub.join("a.cc"), "extern \"C\" int helper(int); extern \"C\" int entry(int x) { return helper(x) + 1; }\n")
            .unwrap();
        fs::write(sub.join("b.cc"), "extern \"C\" int helper(int x) { return x * 3 + 7; }\n").unwrap();
        for name in ["a", "b"] {
            let out = Command::new(&cr_cc)
                .current_dir(&sub)
                .arg(target)
                .args(bc_extra)
                .args(["-O2", "-flto=thin", "-c", &format!("{name}.cc"), "-o", &format!("obj/{name}.o")])
                .output()
                .unwrap();
            assert!(out.status.success(), "{label} {name}: {}", String::from_utf8_lossy(&out.stderr));
        }
        let ld = Command::new(&cr_lld_link)
            .current_dir(&sub)
            .args([
                "/dll",
                "/noentry",
                "/export:entry",
                "/thinlto-index-only:lto/index.txt",
                "/thinlto-prefix-replace:obj/;lto/",
                "obj/a.o",
                "obj/b.o",
            ])
            .output()
            .unwrap();
        assert!(ld.status.success(), "{label} lld-link: {}", String::from_utf8_lossy(&ld.stderr));
        fs::copy(sub.join("lto/a.o.thinlto.bc"), sub.join("lto2/a.o.thinlto.bc")).unwrap();
        let fresh_t = |idx: &str| -> Vec<u8> {
            let out = Command::new(&cr_cc)
                .current_dir(&sub)
                .args([target, "-x", "ir", "-O2", "-c", "obj/a.o", &format!("-fthinlto-index={idx}"), "-o", "out.o"])
                .output()
                .unwrap();
            assert!(out.status.success(), "{label} backend: {}", String::from_utf8_lossy(&out.stderr));
            let b = fs::read(sub.join("out.o")).unwrap();
            fs::remove_file(sub.join("out.o")).unwrap();
            b
        };
        let t_ref1 = fresh_t("lto/a.o.thinlto.bc");
        let t_ref2 = fresh_t("lto2/a.o.thinlto.bc");
        assert!(is_valid_object_bytes(&t_ref1) && is_valid_object_bytes(&t_ref2));
        assert_ne!(strip_coff_ts(t_ref1.clone()), strip_coff_ts(t_ref2.clone()), "{label} must differ across lto/ vs lto2/");
        let mk_t = |idx: &str| -> Vec<String> {
            [
                spy.to_string_lossy().as_ref(),
                target,
                "-x",
                "ir",
                "-O2",
                "-c",
                "obj/a.o",
                &format!("-fthinlto-index={idx}"),
                "-o",
                "out.o",
            ]
            .into_iter()
            .map(String::from)
            .collect()
        };
        let before = spy_calls();
        assert!(matches!(
            run_in_cwd(&co.repo.pool, &co.repo.db, &sub, &mk_t("lto/a.o.thinlto.bc")),
            ActionExecOutcome::Miss { exit_code: 0, .. }
        ));
        assert_eq!(strip_coff_ts(fs::read(sub.join("out.o")).unwrap()), strip_coff_ts(t_ref1));
        assert!(matches!(
            run_in_cwd(&co.repo.pool, &co.repo.db, &sub, &mk_t("lto2/a.o.thinlto.bc")),
            ActionExecOutcome::Miss { exit_code: 0, .. }
        ));
        assert_eq!(spy_calls(), before + 2, "{label} lto2/ must miss");
        assert_eq!(strip_coff_ts(fs::read(sub.join("out.o")).unwrap()), strip_coff_ts(t_ref2));
    }

    // R2-1: -fprofile-use=p1/x.profdata vs p2/x.profdata (identical bytes) on MSVC target must miss.
    let profdata = Command::new("llvm-profdata")
        .arg("--help")
        .output()
        .is_ok_and(|o| o.status.success())
        .then(|| PathBuf::from("llvm-profdata"))
        .or_else(|| {
            let out = Command::new("xcrun").args(["--find", "llvm-profdata"]).output().ok().filter(|o| o.status.success())?;
            let p = PathBuf::from(String::from_utf8_lossy(&out.stdout).trim());
            p.is_file().then_some(p)
        });
    if let Some(profdata) = profdata {
        fs::create_dir_all(work.join("p1")).unwrap();
        fs::create_dir_all(work.join("p2")).unwrap();
        fs::write(work.join("p.proftext"), "entry\n# Func Hash:\n0\n# Num Counters:\n1\n# Counter Values:\n10\n").unwrap();
        let pd =
            Command::new(&profdata).current_dir(&work).args(["merge", "-output=p1/x.profdata", "p.proftext"]).output().unwrap();
        assert!(pd.status.success(), "{}", String::from_utf8_lossy(&pd.stderr));
        fs::copy(work.join("p1/x.profdata"), work.join("p2/x.profdata")).unwrap();
        let fresh_p = |pf: &str| -> Vec<u8> {
            let out = Command::new(&cr_cc)
                .current_dir(&work)
                .args([
                    "--target=x86_64-pc-windows-msvc",
                    "-x",
                    "ir",
                    "-O2",
                    "-g",
                    &format!("-fprofile-use={pf}"),
                    "-c",
                    "obj/a.o",
                    "-fthinlto-index=lto/a.o.thinlto.bc",
                    "-o",
                    "outp.o",
                ])
                .output()
                .unwrap();
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
            let b = fs::read(work.join("outp.o")).unwrap();
            fs::remove_file(work.join("outp.o")).unwrap();
            b
        };
        let p_ref1 = fresh_p("p1/x.profdata");
        let p_ref2 = fresh_p("p2/x.profdata");
        assert_ne!(strip_coff_ts(p_ref1.clone()), strip_coff_ts(p_ref2.clone()));
        let mk_p = |pf: &str| -> Vec<String> {
            [
                spy.to_string_lossy().as_ref(),
                "--target=x86_64-pc-windows-msvc",
                "-x",
                "ir",
                "-O2",
                "-g",
                &format!("-fprofile-use={pf}"),
                "-c",
                "obj/a.o",
                "-fthinlto-index=lto/a.o.thinlto.bc",
                "-o",
                "outp.o",
            ]
            .into_iter()
            .map(String::from)
            .collect()
        };
        let before = spy_calls();
        assert!(matches!(run_exec(&mk_p("p1/x.profdata")), ActionExecOutcome::Miss { exit_code: 0, .. }));
        assert_eq!(strip_coff_ts(fs::read(work.join("outp.o")).unwrap()), strip_coff_ts(p_ref1));
        assert!(matches!(run_exec(&mk_p("p1/x.profdata")), ActionExecOutcome::Hit { .. }));
        assert!(matches!(run_exec(&mk_p("p2/x.profdata")), ActionExecOutcome::Miss { exit_code: 0, .. }));
        assert_eq!(spy_calls(), before + 2, "p2/x.profdata must miss on MSVC target");
        assert_eq!(strip_coff_ts(fs::read(work.join("outp.o")).unwrap()), strip_coff_ts(p_ref2));
    } else {
        eprintln!("skipping MSVC -fprofile-use= path test: missing llvm-profdata");
    }
}

#[test]
fn profile_file_toctou_refuses_store() {
    use std::os::unix::fs::PermissionsExt;
    let co = Checkout::new("prof-toctou");
    let a = co.out("A");
    let shim = co.root.join("prof-shim/clang++");
    fs::create_dir_all(shim.parent().unwrap()).unwrap();
    fs::write(
        &shim,
        r#"#!/bin/sh
mode=; out=; mf=; src=; prof=; prev=
for a in "$@"; do
  case "$prev" in
    -o) out=$a; prev=; continue ;;
    -MF) mf=$a; prev=; continue ;;
    -MQ|-MT) prev=; continue ;;
  esac
  case "$a" in
    --version) echo "prof-shim clang 1.0"; exit 0 ;;
    -E) mode=E ;; -c) mode=C ;;
    -o|-MF|-MQ|-MT) prev=$a ;;
    -fprofile-use=*|-fprofile-instr-use=*|-fprofile-sample-use=*) prof=${a#*=} ;;
    -*) ;;
    *) src=$a ;;
  esac
done
[ -n "$mf" ] && printf '%s: %s\n' "${out:-a.o}" "$src" > "$mf"
if [ "$mode" = E ]; then cat "$src"; else printf 'OBJ:%s\n' "$(cat "$prof")" > "$out"; fi
"#,
    )
    .unwrap();
    fs::set_permissions(&shim, fs::Permissions::from_mode(0o755)).unwrap();
    let ctx = ActionExecCtx { cwd: a.clone(), ..ActionExecCtx::from_current_process() };

    for (idx, flag) in ["-fprofile-use=", "-fprofile-instr-use=", "-fprofile-sample-use="].iter().enumerate() {
        let prof = a.join(format!("p{idx}.prof"));
        fs::write(&prof, "v1-profile-data").unwrap();
        let args = command(shim.to_str().unwrap(), &[&format!("{flag}p{idx}.prof")]);

        let ActionLookupOutcome::Miss(m) = ActionCache::lookup_in_ctx(&co.repo.pool, &co.repo.db, &args, &ctx, None).unwrap()
        else {
            panic!("expected miss for {flag}");
        };
        assert_eq!(m.profile_inputs.len(), 1);
        assert_eq!(m.profile_stats.len(), 1);
        let mut compat_val = serde_json::to_value(&m).unwrap();
        compat_val.as_object_mut().unwrap().remove("profile_stats");
        let compat: PreparedCompileMiss = serde_json::from_value(compat_val).unwrap();
        assert!(compat.profile_stats.is_empty());

        fs::write(&prof, "v2-profile-data").unwrap();
        compile(&a, &args);
        assert!(
            ActionCache::store_prepared(&co.repo.pool, &co.repo.db, &m).unwrap().is_none(),
            "swapped profile file for {flag} must reject store_prepared"
        );
        assert_eq!(ActionCache::stats(&co.repo.db).unwrap().stored_entries, idx);

        // Restoring v1 must still miss (neither cc: nor dm: poisoned).
        fs::write(&prof, "v1-profile-data").unwrap();
        let _ = fs::remove_file(a.join("obj/a.o"));
        let ActionLookupOutcome::Miss(m2) = ActionCache::lookup_in_ctx(&co.repo.pool, &co.repo.db, &args, &ctx, None).unwrap()
        else {
            panic!("expected miss after restore for {flag}");
        };
        assert_eq!(m2.profile_stats.len(), 1);

        // R2-4 swap-and-restore TOCTOU: lookup P -> swap to Q & compile -> restore P -> refuse store.
        let _ = layr_objects::fsutil::advance_clock_marker(&prof);
        fs::write(&prof, "v2-profile-data").unwrap();
        compile(&a, &args);
        let _ = layr_objects::fsutil::advance_clock_marker(&prof);
        fs::write(&prof, "v1-profile-data").unwrap();
        assert!(
            ActionCache::store_prepared(&co.repo.pool, &co.repo.db, &m2).unwrap().is_none(),
            "swap-and-restore profile file for {flag} must reject store_prepared"
        );
        assert_eq!(ActionCache::stats(&co.repo.db).unwrap().stored_entries, idx);

        // Unmutated compile stores and hits cleanly.
        assert_eq!(co.build(&a, &args), Ok("miss"));
        assert_eq!(co.build(&a, &args), Ok("hit"));
    }
}

#[test]
fn clang_cold_miss_single_preprocess_and_deferred_mmd_soundness() {
    use std::os::unix::fs::PermissionsExt;
    if !system_clang() {
        return;
    }
    let co = Checkout::new("u3a-mmd");
    let (a, b) = (co.out("A"), co.out("B"));
    let (inc, sys) = (co.root.join("inc"), co.root.join("sys"));
    fs::create_dir_all(&inc).unwrap();
    fs::create_dir_all(&sys).unwrap();
    fs::write(inc.join("u.h"), "#define U 11\n").unwrap();
    fs::write(sys.join("s.h"), "#define S 22\n").unwrap();
    fs::write(co.root.join("src/plain.c"), "#include \"u.h\"\n#include <s.h>\nint f(void) { return U + S; }\n").unwrap();

    let spy_log = co.root.join("clang_spy.log");
    let spy = co.root.join("clang-spy");
    fs::write(&spy, format!("#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nexec clang \"$@\"\n", spy_log.display())).unwrap();
    fs::set_permissions(&spy, fs::Permissions::from_mode(0o755)).unwrap();

    let args: Vec<String> = [
        spy.to_string_lossy().as_ref(),
        "-ffile-compilation-dir=.",
        "-MMD",
        "-MF",
        "obj/plain.o.d",
        "-I../../inc",
        "-isystem",
        "../../sys",
        "-c",
        "../../src/plain.c",
        "-o",
        "obj/plain.o",
    ]
    .into_iter()
    .map(String::from)
    .collect();

    assert_eq!(co.build(&a, &args), Ok("miss"));
    let lines: Vec<String> = fs::read_to_string(&spy_log).unwrap().lines().map(str::to_owned).collect();
    let count_tok = |tok: &str| lines.iter().filter(|l| l.split_whitespace().any(|t| t == tok)).count();
    assert_eq!(count_tok("-E"), 1, "expected exactly 1 -E pass, got {lines:?}");
    assert_eq!(count_tok("-M"), 0, "expected 0 -M passes, got {lines:?}");
    assert_eq!(count_tok("-frewrite-includes"), 0, "expected 0 -frewrite-includes passes, got {lines:?}");
    assert_eq!(count_tok("-c"), 1, "expected 1 -c pass, got {lines:?}");
    let dep_a = fs::read_to_string(a.join("obj/plain.o.d")).unwrap();
    assert!(dep_a.contains("u.h") && !dep_a.contains("s.h"), "unexpected -MMD depfile: {dep_a:?}");
    let obj_a = fs::read(a.join("obj/plain.o")).unwrap();

    let _ = fs::remove_file(&spy_log);
    fs::remove_file(a.join("obj/plain.o")).unwrap();
    fs::remove_file(a.join("obj/plain.o.d")).unwrap();
    assert_eq!(co.build(&a, &args), Ok("hit"));
    assert_eq!(ActionCache::stats(&co.repo.db).unwrap().direct_hits, 1);
    let hit_lines: Vec<String> = fs::read_to_string(&spy_log).unwrap_or_default().lines().map(str::to_owned).collect();
    assert!(
        hit_lines.iter().all(|l| l.trim() == "--version"),
        "direct hit must not run preprocessor or compiler, got {hit_lines:?}"
    );
    assert_eq!(fs::read(a.join("obj/plain.o")).unwrap(), obj_a);
    assert_eq!(fs::read_to_string(a.join("obj/plain.o.d")).unwrap(), dep_a);

    assert_eq!(co.build(&b, &args), Ok("hit"));
    assert_eq!(fs::read(b.join("obj/plain.o")).unwrap(), obj_a);
    let dep_b = fs::read_to_string(b.join("obj/plain.o.d")).unwrap();
    assert!(dep_b.contains("u.h") && !dep_b.contains("s.h"), "cross-out-dir cc: hit depfile wrong: {dep_b:?}");

    // Closed race: non-Ready (DirectPrep::Disabled via -imacros) + `-MMD` + `!__has_include`.
    fs::write(co.root.join("src/im.h"), "#define IM 1\n").unwrap();
    fs::write(
        co.root.join("src/race.c"),
        "#if !__has_include(\"new.h\")\n#include \"u.h\"\n#endif\nint g(void) { return IM; }\n",
    )
    .unwrap();
    let race_args: Vec<String> = [
        "clang",
        "-MMD",
        "-MF",
        "obj/race.o.d",
        "-imacros",
        "../../src/im.h",
        "-I../../inc",
        "-c",
        "../../src/race.c",
        "-o",
        "obj/race.o",
    ]
    .into_iter()
    .map(String::from)
    .collect();
    let ctx = ActionExecCtx { cwd: a.clone(), ..ActionExecCtx::from_current_process() };
    let ActionLookupOutcome::Miss(m) = ActionCache::lookup_in_ctx(&co.repo.pool, &co.repo.db, &race_args, &ctx, None).unwrap()
    else {
        panic!("expected miss for race.c");
    };
    assert!(matches!(m.direct_prep, DirectPrep::Disabled));
    assert!(m.depfile.is_some(), "non-Ready deferred -MMD must capture eager depfile");
    std::thread::sleep(std::time::Duration::from_millis(5));
    fs::write(inc.join("new.h"), "#define NEW 1\n").unwrap();
    let status = Command::new("clang").current_dir(&a).args(&race_args[1..]).status().unwrap();
    assert!(status.success());
    assert!(ActionCache::store_prepared(&co.repo.pool, &co.repo.db, &m).unwrap().is_none());
    assert!(lookup_action_oid(&co.repo.db, &m.action_key).unwrap().is_none());
}

#[test]
fn thinlto_config_file_default_target_uses_codeview() {
    let Some(llvm_bin) = ["/work/m160-seal-apple/src/third_party/llvm-build/Release+Asserts/bin"]
        .into_iter()
        .map(PathBuf::from)
        .find(|p| p.join("clang++").is_file() && p.join("lld-link").is_file())
    else {
        eprintln!("skipping thinlto_config_file_default_target_uses_codeview: missing Chromium LLVM");
        return;
    };
    let co = Checkout::new("tlto-cfg-cv");
    let work = co.out("work");
    let bindir = co.root.join("cfgbin");
    fs::create_dir_all(work.join("obj")).unwrap();
    fs::create_dir_all(work.join("lto")).unwrap();
    fs::create_dir_all(work.join("lto2")).unwrap();
    fs::create_dir_all(&bindir).unwrap();
    let cfg_cc = bindir.join("clang++");
    fs::copy(llvm_bin.join("clang++"), &cfg_cc).unwrap();
    fs::write(bindir.join("clang++.cfg"), "--target=x86_64-pc-windows-msvc\n").unwrap();
    let ver = Command::new(&cfg_cc).arg("--version").output().unwrap();
    assert!(ver.status.success());
    assert!(
        String::from_utf8_lossy(&ver.stdout).contains("Target: x86_64-pc-windows-msvc"),
        "expected clang++.cfg Target: override, got: {}",
        String::from_utf8_lossy(&ver.stdout)
    );
    fs::write(work.join("a.cc"), "extern \"C\" int helper(int); extern \"C\" int entry(int x) { return helper(x) + 1; }\n")
        .unwrap();
    fs::write(work.join("b.cc"), "extern \"C\" int helper(int x) { return x * 3 + 7; }\n").unwrap();
    for name in ["a", "b"] {
        let out = Command::new(&cfg_cc)
            .current_dir(&work)
            .args(["-O2", "-g", "-flto=thin", "-c", &format!("{name}.cc"), "-o", &format!("obj/{name}.o")])
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    }
    let link = Command::new(llvm_bin.join("lld-link"))
        .current_dir(&work)
        .args([
            "/dll",
            "/noentry",
            "/export:entry",
            "/thinlto-index-only:lto/index.rsp",
            "/thinlto-prefix-replace:obj/;lto/",
            "obj/a.o",
            "obj/b.o",
        ])
        .output()
        .unwrap();
    assert!(link.status.success(), "{}", String::from_utf8_lossy(&link.stderr));
    fs::copy(work.join("lto/a.o.thinlto.bc"), work.join("lto2/a.o.thinlto.bc")).unwrap();
    let a1: Vec<String> = [
        cfg_cc.to_string_lossy().as_ref(),
        "-x",
        "ir",
        "-O2",
        "-g",
        "-c",
        "obj/a.o",
        "-fthinlto-index=lto/a.o.thinlto.bc",
        "-o",
        "out.o",
    ]
    .into_iter()
    .map(String::from)
    .collect();
    let mut a2 = a1.clone();
    a2[7] = "-fthinlto-index=lto2/a.o.thinlto.bc".into();
    assert!(matches!(run_in_cwd(&co.repo.pool, &co.repo.db, &work, &a1), ActionExecOutcome::Miss { exit_code: 0, .. }));
    let o1 = fs::read(work.join("out.o")).unwrap();
    assert!(matches!(run_in_cwd(&co.repo.pool, &co.repo.db, &work, &a2), ActionExecOutcome::Miss { exit_code: 0, .. }));
    let o2 = fs::read(work.join("out.o")).unwrap();
    let strip_ts = |mut b: Vec<u8>| {
        if b.len() >= 8 {
            b[4..8].fill(0);
        }
        b
    };
    assert_ne!(strip_ts(o1), strip_ts(o2), "config-file MSVC default target must separate lto/ vs lto2/");
}

#[test]
fn profile_symlink_retarget_refuses_seed_and_store() {
    use super::seed::{CompDbEntry, SeedOptions, seed_compdb};
    use std::os::unix::fs::{PermissionsExt, symlink};
    let co = Checkout::new("prof-symlink");
    let a = co.out("A");
    let shim = co.root.join("prof-sym-shim/clang++");
    fs::create_dir_all(shim.parent().unwrap()).unwrap();
    fs::write(
        &shim,
        r#"#!/bin/sh
mode=; out=; mf=; src=; prof=; prev=
for a in "$@"; do
  case "$prev" in
    -o) out=$a; prev=; continue ;;
    -MF) mf=$a; prev=; continue ;;
    -MQ|-MT) prev=; continue ;;
  esac
  case "$a" in
    --version) echo "prof-sym-shim clang 1.0"; exit 0 ;;
    -E) mode=E ;; -c) mode=C ;;
    -o|-MF|-MQ|-MT) prev=$a ;;
    -fprofile-use=*) prof=${a#*=} ;;
    -*) ;;
    *) src=$a ;;
  esac
done
[ -n "$mf" ] && printf '%s: %s\n' "${out:-a.o}" "$src" > "$mf"
if [ "$mode" = E ]; then cat "$src"; else printf 'OBJ:%s\n' "$(cat "$prof")" > "$out"; fi
"#,
    )
    .unwrap();
    fs::set_permissions(&shim, fs::Permissions::from_mode(0o755)).unwrap();
    let p1 = a.join("p1.prof");
    let p2 = a.join("p2.prof");
    fs::write(&p1, "profile-one").unwrap();
    fs::write(&p2, "profile-two").unwrap();
    let f2 = fs::File::open(&p2).unwrap();
    layr_objects::fsutil::set_mtime(&f2, std::time::SystemTime::now() - std::time::Duration::from_secs(60)).unwrap();
    drop(f2);
    let cur = a.join("cur");
    symlink(&p1, &cur).unwrap();
    let args = command(shim.to_str().unwrap(), &["-fprofile-use=cur"]);
    let ctx = ActionExecCtx { cwd: a.clone(), ..ActionExecCtx::from_current_process() };

    // 1. Store TOCTOU: lookup cur->p1, retarget cur->p2 and compile, restore cur->p1 -> must refuse store.
    let ActionLookupOutcome::Miss(m) = ActionCache::lookup_in_ctx(&co.repo.pool, &co.repo.db, &args, &ctx, None).unwrap() else {
        panic!("expected miss");
    };
    assert_eq!(m.profile_link_stats.len(), 1);
    assert!(!m.profile_link_stats[0].is_empty());
    let _ = layr_objects::fsutil::advance_clock_marker(&cur);
    fs::remove_file(&cur).unwrap();
    symlink(&p2, &cur).unwrap();
    compile(&a, &args);
    let _ = layr_objects::fsutil::advance_clock_marker(&cur);
    fs::remove_file(&cur).unwrap();
    symlink(&p1, &cur).unwrap();
    assert!(ActionCache::store_prepared(&co.repo.pool, &co.repo.db, &m).unwrap().is_none());

    // 2. Seed freshness: compile with cur->p1, retarget cur->older p2 -> seed must skip stale object.
    let _ = layr_objects::fsutil::advance_clock_marker(&cur);
    compile(&a, &args);
    let _ = layr_objects::fsutil::advance_clock_marker(&a.join("obj/a.o"));
    fs::remove_file(&cur).unwrap();
    symlink(&p2, &cur).unwrap();
    let entry = CompDbEntry {
        directory: a.to_string_lossy().to_string(),
        command: None,
        arguments: Some(args.clone()),
        file: None,
        output: Some("obj/a.o".into()),
    };
    let opts = SeedOptions { jobs: Some(1), ..SeedOptions::default() };
    let rep = seed_compdb(&co.repo.pool, &co.repo.db, &[entry], &opts).unwrap();
    assert_eq!((rep.seeded, rep.skipped_stale), (0, 1));
}

#[test]
fn dash_b_search_dir_passes_through_uncached() {
    let co = Checkout::new("dash-b-pass");
    let out = co.out("A");
    let ctx = ActionExecCtx { cwd: out, ..ActionExecCtx::from_current_process() };
    let args = command("cc", &["-B", "/tmp/custom-tools"]);
    assert!(matches!(
        ActionCache::lookup_in_ctx(&co.repo.pool, &co.repo.db, &args, &ctx, None).unwrap(),
        ActionLookupOutcome::Passthrough { .. }
    ));
}
