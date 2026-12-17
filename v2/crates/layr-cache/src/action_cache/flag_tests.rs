//! Flag classification and keys for Chromium compile commands (GN, macOS arm64).
use super::*;
use layr_core::Repo;
use std::process::Command;

// The flags of one Blink compile that are not -I, -D or -W, in GN order.
// Paths are relative to an out-dir two levels below the checkout.
const CHROMIUM_FLAGS: &[&str] = &[
    "-fno-delete-null-pointer-checks", "-fno-strict-overflow", "-fno-ident", "-fno-math-errno",
    "-fno-strict-aliasing", "-fstack-protector", "-fdiagnostics-show-inlining-chain",
    "-fcolor-diagnostics", "-fmerge-all-constants", "-fcrash-diagnostics-dir=../../tools/clang/crashreports",
    "-fno-lifetime-dse", "-mllvm", "-instcombine-lower-dbg-declare=0", "-mllvm",
    "-split-threshold-for-reg-with-hint=0", "-ffp-contract=off", "-fcomplete-member-pointers",
    "--target=arm64-apple-macos", "-mno-outline", "-no-canonical-prefixes", "-ffile-compilation-dir=.",
    "--warning-suppression-mappings=../../build/config/warning_suppression.txt",
    "-fno-omit-frame-pointer", "-ftrivial-auto-var-init=pattern", "-mmacos-version-min=13.0",
    "-fsanitize=array-bounds", "-fsanitize=return", "-fsanitize-trap=array-bounds", "-fsanitize-trap=return",
    "-fsanitize-ignore-for-ubsan-feature=array-bounds", "-fsanitize-ignore-for-ubsan-feature=return",
    "-fvisibility=hidden", "-O2", "-g0", "-std=c++23", "-fno-exceptions", "-fno-rtti", "-nostdinc++",
    "-isystem../../third_party/libc++/src/include", "-fvisibility-inlines-hidden",
    "-fmodule-name=//third_party/blink/renderer/core:core_hot_Private",
    "-Wall", "-Wno-unused-variable", "-Wexit-time-destructors", "-Wno-#warnings", "-Werror=return-type",
    "-Xclang", "-sys-header-deps", "-I../..", "-DNDEBUG",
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
        let repo = Repo::init(&root.join("home"), "chromium").unwrap();
        for dir in ["src", "build/config", "out/A/obj", "out/B/obj"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        fs::write(root.join("src/a.h"), "#define VALUE 7\n").unwrap();
        fs::write(root.join("src/a.cc"), "#include \"a.h\"\nint value() { return VALUE; }\n").unwrap();
        fs::write(root.join("build/config/warning_suppression.txt"), "[unused-variable]\nsrc:*/third_party/*\n").unwrap();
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
        parse_cacheable_compile(&self.repo.db, &args[0], &args[1..], &self.out("A"))
    }
}

impl Drop for Checkout {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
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
    fs::write(&path, r#"#!/bin/sh
mode=; out=; mf=; src=; supp=; tgt=; prev=; md=
for a in "$@"; do
  case "$prev" in
    -o) out=$a; prev=; continue ;;
    -MF) mf=$a; prev=; continue ;;
    -MQ|-MT) tgt=$a; prev=; continue ;;
    -isysroot) prev=; continue ;;
    -mllvm) case "$a" in -*) ;; *) echo "bad -mllvm value $a" >&2; exit 7 ;; esac; prev=; continue ;;
  esac
  case "$a" in
    --version) echo "layr test stub clang 1.0"; exit 0 ;;
    -E) mode=E ;;
    -c) mode=C ;;
    -o|-MF|-MQ|-MT|-mllvm|-isysroot) prev=$a ;;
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
"#).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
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
    let digest = blake3::hash(&fs::read(checkout.out("A").join(SUPPRESSIONS)).unwrap()).to_hex();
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
    fs::copy(checkout.out("A").join(SUPPRESSIONS), &copy).unwrap();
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
        (&["-fno-ident", "-fnew-flag", "-fnewer-flag"], "unsupported flag -fnew-flag"),
    ];
    let gcc = command("g++", &["-no-canonical-prefixes"]);
    assert_eq!(checkout.parse(&gcc).err().as_deref(), Some("unsupported flag -no-canonical-prefixes"));
    for (flags, reason) in cases {
        assert_eq!(checkout.parse(&command("clang++", flags)).err().as_deref(), Some(*reason), "{flags:?}");
    }
    let long = format!("-f{}", "x".repeat(300));
    assert!(checkout.parse(&command("clang++", &[&long])).unwrap_err().len() < 160);

    // The reason reaches the lookup result and the stats file.
    let a = checkout.out("A");
    assert_eq!(checkout.build(&a, &command("clang++", &["-fno-new-unknown-flag"])), Err(cases[0].1.into()));
    let mut no_c = command("clang++", &[]);
    no_c.retain(|arg| arg != "-c");
    assert_eq!(checkout.build(&a, &no_c), Err("no -c".into()));
    let stats = ActionCache::stats(&checkout.repo.db).unwrap();
    assert_eq!(stats.passthroughs, 2);
    assert_eq!(stats.passthrough_reasons, BTreeMap::from([(cases[0].1.into(), 1), ("no -c".into(), 1)]));
}

#[test]
fn passthrough_reasons_are_bounded() {
    let checkout = Checkout::new("bounded");
    for n in 0..MAX_PASSTHROUGH_REASONS + 5 {
        bump_counter(&checkout.repo.db, CounterKind::Passthrough(&format!("unsupported flag -f{n}"))).unwrap();
    }
    bump_counter(&checkout.repo.db, CounterKind::Passthrough("unsupported flag -f0")).unwrap();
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
    fs::remove_file(a.join("obj/a.o")).unwrap();
    assert_eq!(checkout.build(&a, &args), Ok("hit"));
    let object = fs::read(a.join("obj/a.o")).unwrap();
    assert_eq!(object, fs::read(a.join("obj/reference.o")).unwrap());

    // Other suppression contents, same path: a miss and a new object.
    fs::write(a.join(SUPPRESSIONS), "[unused-variable]\nsrc:*/v8/*\n").unwrap();
    assert_eq!(checkout.build(&a, &args), Ok("miss"));
    assert_ne!(fs::read(a.join("obj/a.o")).unwrap(), object);
    assert_eq!(checkout.build(&a, &args), Ok("hit"));
}

// System Clang: every flag of the list that it accepts, plus a real SDK on macOS.
fn real_flags(sdk: &mut String) -> Vec<&str> {
    let mut flags = vec![
        "-fno-delete-null-pointer-checks", "-fno-strict-overflow", "-fno-ident", "-fstack-protector",
        "-fmerge-all-constants", "-fcrash-diagnostics-dir=../../crashreports", "-ffp-contract=off",
        "-fcomplete-member-pointers", "-no-canonical-prefixes", "-ftrivial-auto-var-init=pattern",
        "-fsanitize=array-bounds", "-fsanitize=return", "-fsanitize-trap=array-bounds", "-fsanitize-trap=return",
        "-fmodule-name=//src:a", "-ffile-compilation-dir=.", "-Wno-unused-variable", "-Wexit-time-destructors",
        // Full debug info: with -ffile-compilation-dir=. the object must not hold the out-dir.
        "-O2", "-g", "-I../../src",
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
    let restored = (fs::read(b.join("obj/a.o")).unwrap(), fs::read_to_string(b.join("obj/a.o.d")).unwrap());
    assert!(restored.1.contains("../../src/a.h"), "{}", restored.1);
    compile(&b, &args);
    let uncached = (fs::read(b.join("obj/a.o")).unwrap(), fs::read_to_string(b.join("obj/a.o.d")).unwrap());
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
    fs::create_dir_all(root.join("sdk/usr/include")).unwrap();
    fs::create_dir_all(root.join("sys")).unwrap();
    fs::write(root.join("sdk/usr/include/sdk_value.h"), "#define SDK_VALUE 1\n").unwrap();
    fs::write(root.join("sys/sys_value.h"), "#define SYS_VALUE 2\n").unwrap();
    fs::write(root.join("src/a.c"), "#include <sdk_value.h>\n#include <sys_value.h>\nint value(void) { return SDK_VALUE + SYS_VALUE; }\n").unwrap();
    // Darwin searches <-isysroot>/usr/include. Other targets use --sysroot for that.
    let sysroot: &[&str] = if cfg!(target_os = "macos") { &["-isysroot", "../../sdk"] } else { &["--sysroot=../../sdk"] };
    let mut args = command("clang", &[sysroot, &["-isystem", "../../sys", "-fno-ident", "-Wno-unused-variable"]].concat());
    let input = args.iter().position(|a| a == "../../src/a.cc").unwrap();
    args[input] = "../../src/a.c".into();
    let a = checkout.out("A");
    let object = || fs::read(a.join("obj/a.o")).unwrap();

    assert_eq!(checkout.build(&a, &args), Ok("miss"));
    assert_eq!(checkout.build(&a, &args), Ok("hit"));
    let first = object();
    fs::write(root.join("sdk/usr/include/sdk_value.h"), "#define SDK_VALUE 100\n").unwrap();
    assert_eq!(checkout.build(&a, &args), Ok("miss"));
    let second = object();
    assert_ne!(first, second);
    assert_eq!(checkout.build(&a, &args), Ok("hit"));
    fs::write(root.join("sys/sys_value.h"), "#define SYS_VALUE 200\n").unwrap();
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
    fs::create_dir_all(root.join("sys")).unwrap();
    fs::write(root.join("sys/sys_value.h"), "#define SYS_VALUE 2\n").unwrap();
    fs::write(root.join("src/a.c"), "#include <sys_value.h>\n#include \"a.h\"\nint value(void) { return SYS_VALUE + VALUE; }\n").unwrap();
    let c_command = |flags: &[&str]| {
        let mut args = command("clang", &[&["-isystem", "../../sys", "-fno-ident", "-ffile-compilation-dir=."], flags].concat());
        let input = args.iter().position(|a| a == "../../src/a.cc").unwrap();
        args[input] = "../../src/a.c".into();
        args
    };
    let with = c_command(&["-Xclang", "-sys-header-deps"]);
    let (a, b) = (checkout.out("A"), checkout.out("B"));
    let outputs = |dir: &Path| (fs::read(dir.join("obj/a.o")).unwrap(), fs::read_to_string(dir.join("obj/a.o.d")).unwrap());

    assert_eq!(checkout.build(&a, &with), Ok("miss"));
    assert_eq!(checkout.build(&b, &with), Ok("hit"));
    let restored = outputs(&b);
    assert!(restored.1.contains("sys_value.h") && restored.1.contains("a.h"), "{}", restored.1);
    compile(&b, &with);
    assert_eq!(restored, outputs(&b));
    // An edit of the system header misses, then hits again.
    fs::write(root.join("sys/sys_value.h"), "#define SYS_VALUE 20\n").unwrap();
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
    fs::write(checkout.root.join("src/a.m"), r#"#include "a.h"
__attribute__((objc_root_class)) @interface Box { id item; } - (int)value; @end
@implementation Box - (int)value { int (^block)(void) = ^{ return VALUE; }; return block(); } @end
"#).unwrap();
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
    let object = fs::read(a.join("obj/a.o")).unwrap();
    fs::remove_file(a.join("obj/a.o")).unwrap();
    assert_eq!(checkout.build(&a, &args), Ok("hit"));
    assert_eq!(fs::read(a.join("obj/a.o")).unwrap(), object);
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
        let object = fs::read(a.join("obj/a.o")).unwrap();
        fs::remove_file(a.join("obj/a.o")).unwrap();
        assert_eq!(checkout.build(&a, &args), Ok("hit"), "{name}");
        assert_eq!(fs::read(a.join("obj/a.o")).unwrap(), object);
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
    fs::write(checkout.root.join("src/a.cc"), "long value() { return __cplusplus; }\n").unwrap();
    let a = checkout.out("A");
    let old_last = command("clang++", &["-std=c++20", "-std=c++17"]);
    let new_last = command("clang++", &["-std=c++17", "-std=c++20"]);
    let build = |args: &[String], want: &'static str| {
        assert_eq!(checkout.build(&a, args), Ok(want));
        let object = fs::read(a.join("obj/a.o")).unwrap();
        fs::remove_file(a.join("obj/a.o")).unwrap();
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
        "-mllvm", "-enable-ext-tsp-block-placement=1",
        "-fno-signed-zeros",
        "-mmmx", "-msse2", "-msse3", "-mssse3", "-msse4.1", "-msse4.2", "-mavx", "-mavx2",
    ];
    let args = command(&compiler, &flags);
    assert_eq!(checkout.build(&a, &args), Ok("miss"));
    let obj = fs::read(a.join("obj/a.o")).unwrap();
    fs::remove_file(a.join("obj/a.o")).unwrap();
    assert_eq!(checkout.build(&a, &args), Ok("hit"));
    assert_eq!(fs::read(a.join("obj/a.o")).unwrap(), obj);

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
    assert_ne!(
        key(&["-mllvm", "-enable-ext-tsp-block-placement=1"]),
        key(&["-mllvm", "-enable-ext-tsp-block-placement=0"]),
    );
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
    fs::write(checkout.root.join("src/avx2_only.h"), "#define AVX2_LANE 256\n").unwrap();
    fs::write(
        checkout.root.join("src/a.cc"),
        "#ifdef __AVX2__\n#include \"avx2_only.h\"\nint lane_width() { return AVX2_LANE; }\n#else\nint lane_width() { return 128; }\n#endif\n",
    ).unwrap();
    let sse = command("clang++", &["-mllvm", "-enable-ext-tsp-block-placement=1", "-fno-signed-zeros", "-msse2", "-mno-avx2"]);
    let avx = command("clang++", &["-mllvm", "-enable-ext-tsp-block-placement=1", "-fno-signed-zeros", "-msse2", "-mavx2"]);
    let compile_and_read = |cmd: &[String], want: &'static str| {
        assert_eq!(checkout.build(&a, cmd), Ok(want));
        let bytes = fs::read(a.join("obj/a.o")).unwrap();
        fs::remove_file(a.join("obj/a.o")).unwrap();
        bytes
    };
    let (sse_obj, avx_obj) = (compile_and_read(&sse, "miss"), compile_and_read(&avx, "miss"));
    assert_ne!(sse_obj, avx_obj);
    assert_eq!((compile_and_read(&sse, "hit"), compile_and_read(&avx, "hit")), (sse_obj.clone(), avx_obj));

    // Editing avx2_only.h must invalidate -mavx2 while keeping -mno-avx2 warm.
    fs::write(checkout.root.join("src/avx2_only.h"), "#define AVX2_LANE 512\n").unwrap();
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
        "--target=x86_64-unknown-linux-gnu", "-m64", "-msse3", "-fPIC",
        "-fno-delete-null-pointer-checks", "-fno-strict-overflow", "-fno-ident", "-fno-math-errno",
        "-fno-strict-aliasing", "-fstack-protector", "-funwind-tables", "-fasynchronous-unwind-tables",
        "-ffunction-sections", "-fdata-sections", "-fno-omit-frame-pointer",
        "-Wa,--crel,--allow-experimental-crel",
        "-fno-tree-vectorize", "-fno-slp-vectorize", "-fno-vectorize",
        "-ffile-compilation-dir=.", "-no-canonical-prefixes", "-O2", "-g0", "-Werror", "-std=c++23",
        "-fno-exceptions", "-fno-rtti",
    ];
    let args = command(&compiler, &linux_flags);
    assert_eq!(checkout.build(&a, &args), Ok("miss"));
    let obj = fs::read(a.join("obj/a.o")).unwrap();
    fs::remove_file(a.join("obj/a.o")).unwrap();
    assert_eq!(checkout.build(&a, &args), Ok("hit"));
    assert_eq!(fs::read(a.join("obj/a.o")).unwrap(), obj);
    let stats = ActionCache::stats(&checkout.repo.db).unwrap();
    assert_eq!((stats.hits, stats.misses, stats.passthroughs), (1, 1, 0));

    // `-Wa,...` must stay in canonical_args (key) while staying out of preprocess_args (`-E -Werror`).
    let parsed = checkout.parse(&command("clang++", &["-Wa,--crel,--allow-experimental-crel", "-fno-tree-vectorize"])).unwrap();
    assert!(parsed.canonical_args.iter().any(|x| x == "-Wa,--crel,--allow-experimental-crel"));
    assert!(!parsed.preprocess_args.iter().any(|x| x.starts_with("-Wa,")));
    assert!(parsed.preprocess_args.iter().any(|x| x == "-fno-tree-vectorize"));

    // Unsafe or malformed `-Wa,...` assembler flags must still pass through fail-closed.
    for bad in ["-Wa,", "-Wa,--crel,", "-Wa,--gdwarf-5", "-Wa,--crel,-al=out.lst", "-Wa,-adhln"] {
        assert_eq!(checkout.parse(&command("clang++", &[bad])).err().as_deref(), Some(format!("unsupported flag {bad}").as_str()), "{bad}");
    }

    if !system_clang() || !cfg!(target_os = "linux") {
        return;
    }
    fs::write(checkout.root.join("src/a.cc"), "extern int ext_fn(int);\nint crel_sum(int x) { return ext_fn(x) + 1; }\n").unwrap();
    let plain = command("clang++", &["-O2", "-Werror", "-fno-tree-vectorize"]);
    let crel = command("clang++", &["-O2", "-Werror", "-fno-tree-vectorize", "-Wa,--crel,--allow-experimental-crel"]);
    let compile_read = |cmd: &[String], want: &'static str| {
        assert_eq!(checkout.build(&a, cmd), Ok(want));
        let bytes = fs::read(a.join("obj/a.o")).unwrap();
        fs::remove_file(a.join("obj/a.o")).unwrap();
        bytes
    };
    let plain_obj = compile_read(&plain, "miss");
    assert_eq!(compile_read(&plain, "hit"), plain_obj);
    // Supported older toolchains (e.g. Clang 18) predate LLVM CREL; probe exact flags before asserting CREL objects.
    let crel_supported = Command::new(&crel[0]).current_dir(&a).args(&crel[1..]).output().is_ok_and(|o| o.status.success());
    let _ = fs::remove_file(a.join("obj/a.o"));
    let _ = fs::remove_file(a.join("obj/a.o.d"));
    if !crel_supported {
        return;
    }
    let crel_obj = compile_read(&crel, "miss");
    assert_ne!(plain_obj, crel_obj, "CREL object must differ from plain ELF object");
    assert_eq!(compile_read(&crel, "hit"), crel_obj);
}
