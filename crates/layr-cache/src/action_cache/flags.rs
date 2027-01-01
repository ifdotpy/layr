//! Compiler flags the action cache understands. A hit replays one object and its optional depfile, so
//! a flag is accepted only when a rule names it: an unknown one can write other files, read files
//! that are not in the key, or skip the object. Order is preserved in the key.
use Shape::*;

/// What may follow the flag name.
#[derive(Clone, Copy, Debug)]
pub(super) enum Shape {
    /// Exactly this spelling.
    Exact,
    /// `-f<name>` and `-fno-<name>` (or `-m`/`-mno-`); the name is stored with its positive prefix.
    Toggle,
    /// Any value, joined or not, as with `-D`: the key holds the spelling.
    Prefix,
    /// `<flag>=<value>`, checked by the function.
    Eq(fn(&str) -> bool),
    /// `<flag>=<value>` with one of these values.
    OneOf(&'static [&'static str]),
    /// `<flag>=<value><sep>...` with every item from one of these lists.
    Each(char, &'static [&'static [&'static str]]),
}

pub(super) const UBSAN: &[&str] = &[
    "undefined",
    "integer",
    "bounds",
    "nullability",
    "alignment",
    "array-bounds",
    "bool",
    "builtin",
    "enum",
    "float-cast-overflow",
    "float-divide-by-zero",
    "implicit-conversion",
    "implicit-integer-truncation",
    "implicit-integer-sign-change",
    "integer-divide-by-zero",
    "local-bounds",
    "nonnull-attribute",
    "null",
    "nullability-arg",
    "nullability-assign",
    "nullability-return",
    "object-size",
    "pointer-overflow",
    "return",
    "returns-nonnull-attribute",
    "shift",
    "shift-base",
    "shift-exponent",
    "signed-integer-overflow",
    "unreachable",
    "unsigned-integer-overflow",
    "unsigned-shift-base",
    "vla-bound",
    "alloc-token",
];

fn word(v: &str) -> bool {
    !v.is_empty() && v.bytes().all(|b| b.is_ascii_alphanumeric())
}
fn digits(v: &str) -> bool {
    !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit())
}
fn dotted(v: &str) -> bool {
    !v.is_empty() && v.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
}
fn version(v: &str) -> bool {
    !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit() || b == b'.')
}
fn some(v: &str) -> bool {
    !v.is_empty()
}
/// Explicit CPUs are deterministic; `native` depends on the host.
fn cpu(v: &str) -> bool {
    v.split('+').next().is_some_and(|b| !b.is_empty() && !b.eq_ignore_ascii_case("native"))
}

/// Driver flags accepted for both Clang and GCC. Checked against real `clang` in `flag_tests.rs`.
pub(super) const DRIVER: &[(Shape, &[&str])] = &[
    (
        Exact,
        &[
            "-g",
            "-g0",
            "-g1",
            "-g2",
            "-g3",
            "-gline-tables-only",
            "-ggdb",
            "-gsimple-template-names",
            "-gno-simple-template-names",
            "-grecord-command-line",
            "-gno-record-command-line",
            "-grecord-gcc-switches",
            "-gno-record-gcc-switches",
            "-O",
            "-O0",
            "-O1",
            "-O2",
            "-O3",
            "-Os",
            "-Oz",
            "-Og",
            "-Ofast",
            "-fstack-protector-strong",
            "-fstack-protector-all",
            "-moutline",
            "-mno-outline",
            "-mmark-bti-property",
            "-pthread",
            "-pipe",
            "-pedantic",
            "-pedantic-errors",
            "-w",
            "-nostdinc",
            "-nostdinc++",
            "-m32",
            "-m64",
            "-ansi",
        ],
    ),
    (
        Toggle,
        &[
            "-fPIC",
            "-fpic",
            "-fPIE",
            "-fpie",
            "-fexceptions",
            "-frtti",
            "-ffunction-sections",
            "-fdata-sections",
            "-funique-section-names",
            "-faddrsig",
            "-fomit-frame-pointer",
            "-fvisibility-inlines-hidden",
            "-fstrict-aliasing",
            "-fcommon",
            "-fcolor-diagnostics",
            "-fmath-errno",
            "-fsigned-zeros",
            "-funwind-tables",
            "-fasynchronous-unwind-tables",
            "-frecord-command-line",
            "-frecord-gcc-switches",
            "-fdelete-null-pointer-checks",
            "-fstrict-overflow",
            "-fident",
            "-fstack-protector",
            "-fmerge-all-constants",
            "-flifetime-dse",
            "-fcomplete-member-pointers",
            "-fdiagnostics-show-inlining-chain",
            "-ftree-vectorize",
            "-fvectorize",
            "-fslp-vectorize",
            "-fobjc-weak",
            "-fblocks",
            "-fobjc-arc",
            "-fobjc-arc-exceptions",
            "-fmodule-local-hints",
            "-fsized-deallocation",
            "-falign-functions",
            "-fobjc-exceptions",
            "-fshort-enums",
            "-fparse-all-comments",
            "-fexperimental-relative-c++-abi-vtables",
            "-mmmx",
            "-msse",
            "-msse2",
            "-msse3",
            "-mssse3",
            "-msse4.1",
            "-msse4.2",
            "-mavx",
            "-mavx2",
            "-mfma",
            "-mf16c",
            "-mbmi",
            "-mbmi2",
            "-mpopcnt",
            "-maes",
            "-mpclmul",
            "-msha",
            "-mavx512f",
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
        ],
    ),
    (
        Prefix,
        &[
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
        ],
    ),
    (Each(',', &[UBSAN]), &["-fsanitize", "-fsanitize-trap", "-fsanitize-ignore-for-ubsan-feature"]),
    (Each(',', &[UBSAN, &["function"]]), &["-fno-sanitize"]),
    (Each('+', &[&["none", "standard", "bti", "pac-ret", "leaf", "b-key", "pc", "gcs"]]), &["-mbranch-protection"]),
    (
        Eq(version),
        &[
            "-mmacos-version-min",
            "-mmacosx-version-min",
            "-miphoneos-version-min",
            "-mios-version-min",
            "-mios-simulator-version-min",
        ],
    ),
    (Eq(cpu), &["-march", "-mcpu", "-mtune"]),
    (Eq(dotted), &["-mtargetos"]),
    (Eq(digits), &["-ferror-limit", "-mprefer-vector-width"]),
    // `-fmodule-name` only names a module: no accepted flag makes Clang read module maps. The crash
    // directory is used by failed compiles, which are never stored.
    (Eq(some), &["--system-header-prefix", "--no-system-header-prefix", "-fmodule-name", "-fcrash-diagnostics-dir"]),
    (OneOf(&["none"]), &["-mprefer-vector-width"]),
    (OneOf(&["simple", "mangled"]), &["-gsimple-template-names"]),
    (OneOf(&["on", "off", "fast", "fast-honor-pragmas"]), &["-ffp-contract"]),
    (OneOf(&["uninitialized", "pattern", "zero"]), &["-ftrivial-auto-var-init"]),
    (OneOf(&["default", "protected", "hidden", "force-hidden"]), &["-fvisibility-global-new-delete"]),
    (OneOf(&["small", "tiny", "kernel", "medium", "large"]), &["-mcmodel"]),
];

/// Clang-only deterministic flags. ThinLTO/LTO produces bitcode in the single `-o` artifact via
/// one `-cc1` job (`-fthinlto-index=` uses the dedicated ThinLTO backend path and stays denied in
/// `allow_flags`). GCC passes through.
pub(super) const DRIVER_CLANG: &[(Shape, &[&str])] = &[
    (Exact, &["-no-canonical-prefixes", "-ObjC", "-ObjC++", "-flto", "-fno-lto"]),
    (OneOf(&["thin", "full"]), &["-flto"]),
    (Toggle, &["-fsplit-lto-unit", "-fwhole-program-vtables", "-fforce-emit-vtables", "-fvirtual-function-elimination"]),
];

/// `clang-cl`-only flags kept separate from `DRIVER_CLANG` so host POSIX `clang` oracle tests stay clean.
pub(super) const DRIVER_CLANG_CL: &[(Shape, &[&str])] = &[
    (
        Exact,
        &[
            "-Qunused-arguments",
            "-fansi-escape-codes",
            "-gcodeview",
            "-gcodeview-ghash",
            "-gcodeview-command-line",
            "-gno-codeview-command-line",
        ],
    ),
    (Eq(digits), &["-fmsc-version"]),
    (Eq(version), &["-fms-compatibility-version"]),
    (Toggle, &["-fms-compatibility", "-fms-extensions"]),
];

/// `-mllvm <option>`: LLVM can write files or print pass output, and the driver cannot tell.
pub(super) const MLLVM: &[(Shape, &[&str])] = &[
    (OneOf(&["0", "1", "true", "false"]), &["-enable-ext-tsp-block-placement"]),
    (OneOf(&["default", "optnone", "optsize", "minsize"]), &["-pgo-cold-func-opt"]),
    (Eq(digits), &["-machine-outliner-reruns"]),
    (Eq(word), &["-instcombine-lower-dbg-declare", "-split-threshold-for-reg-with-hint"]),
];

/// `-Xclang <option>` without its own arguments. `-sys-header-deps` changes only the `-MMD` depfile.
pub(super) const XCLANG: &[(Shape, &[&str])] =
    &[(Exact, &["-sys-header-deps", "-fno-cxx-modules", "-fno-lifetime-safety-inference"]), (Eq(word), &["-falloc-token-mode"])];

/// Soundness-hazard flags that `[action_cache] allow_flags` may never admit (extra outputs,
/// sidecar files, unkeyed inputs, config/plugin indirection, host-dependent tuning,
/// non-deterministic stderr, or non-object modes). Matched after stripping `-` or `--` so
/// both single-dash and double-dash GCC/Clang spellings (e.g. `-specs`/`--specs`,
/// `-coverage`/`--coverage`/`--cover`, `-save-temps`/`--save-temps=obj`) are rejected.
const DENY_ALLOW_NORM_PREFIXES: &[&str] = &[
    "specs",
    "cover",
    "config",
    "save-temps",
    "save-stats",
    "fuse-ld",
    "sysroot",
    "isysroot",
    "include",
    "imacros",
    "iquote",
    "isystem",
    "idirafter",
    "iprefix",
    "iwithprefix",
    "fplugin",
    "fpass-plugin",
    "fdump-",
    "fsyntax-only",
    "emit-ast",
    "emit-llvm",
    "fembed-bitcode",
    "ftime-trace",
    "ftime-report",
    "fproc-stat-report",
    "fsave-optimization-record",
    "foptimization-record-",
    "fstack-usage",
    "fcallgraph-info",
    "fopt-info",
    "aux-info",
    "dumpbase",
    "dumpdir",
    "gsplit-dwarf",
    "fthinlto-index",
    "fthinlto-link-bitcode",
    "flto-jobs",
    "fprofile-",
    "fcs-profile-",
    "fmemory-profile",
    "fcoverage-",
    "ftest-coverage",
    "fmodules",
    "fmodule-",
    "fprebuilt-module-path",
    "fimplicit-module-maps",
    "fbuild-session-file",
    "fdepscan",
    "fdepfile-entry",
    "ivfsoverlay",
    "fsanitize-coverage-",
    "fsanitize-blacklist",
    "fsanitize-ignorelist",
    "fsanitize-system-ignorelist",
    "fxray-always-instrument",
    "fxray-never-instrument",
    "fxray-attr-list",
    "print-",
    "Wa,",
    "Wl,",
    "Wp,",
    "Xclang",
    "mllvm",
];
const DENY_ALLOW_RAW_PREFIXES: &[&str] = &["-o", "-M", "-x", "-B", "-I", "-L"];
const DENY_ALLOW_NORM_EXACT: &[&str] =
    &["c", "E", "S", "P", "H", "dM", "dD", "dN", "dI", "dU", "march=native", "mtune=native", "mcpu=native"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum AllowVerdict {
    Admitted,
    DeniedHazard,
    NotListed,
}

fn matches(rules: &[(Shape, &[&str])], arg: &str) -> bool {
    let (name, value) = arg.split_once('=').map_or((arg, None), |(n, v)| (n, Some(v)));
    rules.iter().any(|(shape, names)| match (shape, value) {
        (Exact, None) => names.contains(&arg),
        (Toggle, None) => {
            names.contains(&arg)
                || ["-fno-", "-mno-"]
                    .iter()
                    .any(|no| arg.strip_prefix(no).is_some_and(|rest| names.iter().any(|n| n[..2] == no[..2] && &n[2..] == rest)))
        }
        (Prefix, _) => names.iter().any(|n| arg.starts_with(n)),
        (Eq(ok), Some(v)) => names.contains(&name) && ok(v),
        (OneOf(set), Some(v)) => names.contains(&name) && set.contains(&v),
        (Each(sep, sets), Some(v)) => names.contains(&name) && v.split(*sep).all(|i| sets.iter().any(|s| s.contains(&i))),
        _ => false,
    })
}

/// `-Wa,`, `-Wl,` and `-Wp,` reach other tools and always contain a comma. Other `-W` options only
/// change diagnostics, and errors are never stored.
fn warning(arg: &str) -> bool {
    arg.strip_prefix("-W").is_some_and(|n| some(n) && n.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_=+#.".contains(&b)))
}

pub(super) fn driver(arg: &str, is_clang: bool) -> bool {
    matches(DRIVER, arg) || (is_clang && matches(DRIVER_CLANG, arg)) || warning(arg)
}
pub(super) fn driver_clang_cl(arg: &str) -> bool {
    matches(DRIVER_CLANG_CL, arg)
}
pub(super) fn mllvm(arg: &str) -> bool {
    matches(MLLVM, arg)
}
pub(super) fn xclang(arg: &str) -> bool {
    matches(XCLANG, arg)
}

/// Check whether `arg` is explicitly listed in `[action_cache] allow_flags` and safe to admit.
/// Rejects all `--` long options so GCC's unambiguous `--<prefix>` abbreviations (e.g. `--cov`,
/// `--sav`, `--write-dependencies`, `--specs`, `--config`) can never bypass the hazard deny-list.
pub(super) fn check_user_allowed(arg: &str, allow_flags: &[String]) -> AllowVerdict {
    if !allow_flags.iter().any(|f| f == arg) {
        return AllowVerdict::NotListed;
    }
    if arg.starts_with("--") {
        return AllowVerdict::DeniedHazard;
    }
    let norm = arg.strip_prefix('-').unwrap_or("");
    if !norm.is_empty()
        && !arg.bytes().any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
        && !DENY_ALLOW_NORM_EXACT.contains(&norm)
        && !DENY_ALLOW_RAW_PREFIXES.iter().any(|p| arg.starts_with(p))
        && !DENY_ALLOW_NORM_PREFIXES.iter().any(|p| norm.starts_with(p))
    {
        AllowVerdict::Admitted
    } else {
        AllowVerdict::DeniedHazard
    }
}
