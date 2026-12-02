#!/bin/bash
# ci: macos overlayfs canary
# Cross-location reuse in this fixture is explicitly opted in with cache-portable/cache.portable.
# A cargo cache works at any path when no crate compiles a path of its folder in: the tests read
# CARGO_MANIFEST_DIR and CARGO_BIN_EXE_<bin> at run time (cargo and nextest set both when an integration
# test runs). A line at another path, and a clone in another store, build nothing again after they take
# the cache. `layr retest doctor`
# names each line that compiles a path in.
# A file of another package keeps its unit warm while it has the same bytes; a compiled-in folder builds again.
# So does a file that a build script generates in OUT_DIR and names by another variable (mime_guess).
#
# The lines belong to the user that runs cargo: on a root run (the Linux CI job) the user who started the job.
. "$(dirname "$0")/lib.sh"
owner_toolchain_env

if [ "$(id -u)" = 0 ]; then
    # The owner is the user who started the job (sudo sets SUDO_USER): its home holds the toolchain that cargo
    # needs. Without sudo, a test user.
    OWN=${SUDO_USER:-layr-u1}
    [ "$OWN" = root ] && OWN=layr-u1
    id $OWN >/dev/null 2>&1 || useradd -m $OWN
    chmod 755 $T $LAYR_ROOT
    # The owner runs the binary from the test folder (the checkout of the runner is not readable by the user).
    cp "$LAYR" "$T/layr" && chmod 755 "$T/layr" && LAYR=$T/layr
    # Cargo of the owner: the cargo of this machine, with a cargo home that the owner can write.
    REAL_CARGO=$(rustup which cargo 2>/dev/null || command -v cargo || true)
    [ -n "$REAL_CARGO" ] || { echo "FATAL: no cargo for the test owner (run with the PATH of the runner)" >&2; exit 1; }
    TOOLS=$(dirname "$REAL_CARGO")
    owner_cargo $OWN
    OWN_HOME=$(getent passwd $OWN | cut -d: -f6)
    owned() { runuser -u $OWN -- env PATH=$OWN_HOME/.cargo/bin:/usr/bin:/bin "$@"; }
    OWNER_ARG="--owner $OWN"
else
    OWN=$(id -un)
    # The cargo of this machine: rustup's proxy, or the one on PATH. The runner may have no cargo on PATH.
    REAL_CARGO=$(rustup which cargo 2>/dev/null || command -v cargo || true)
    [ -n "$REAL_CARGO" ] || { echo "FATAL: no cargo found (install rustup or add its bin folder to PATH)" >&2; exit 1; }
    export PATH="$(dirname "$REAL_CARGO"):$PATH"
    release_cargo
    owned() { "$@"; }
    OWNER_ARG=""
fi
PENV="CARGO_INCREMENTAL=1 RUSTC_WRAPPER="
# cb <folder> <cargo args...>: cargo in a line folder, as the owner of the line.
cb() { local dir=$1; shift; (cd "$dir" && owned env CARGO_NET_OFFLINE=true $PENV cargo "$@" 2>&1); }

# A workspace: the package `anypath` (a binary and a test that reads both paths at run time) and its
# dependency `dep`.
cd /tmp || exit 1
SRC=$T/src
rm -rf "$SRC"; mkdir -p "$SRC/src" "$SRC/tests" "$SRC/dep/src"
printf '[package]\nname = "anypath"\nversion = "0.1.0"\nedition = "2021"\n\n[dependencies]\ndep = { path = "dep" }\n\n[[bin]]\nname = "x"\npath = "src/main.rs"\n\n[workspace]\n' > "$SRC/Cargo.toml"
printf '[package]\nname = "dep"\nversion = "0.1.0"\nedition = "2021"\n' > "$SRC/dep/Cargo.toml"
echo 'pub fn one() -> i32 { 1 }' > "$SRC/dep/src/lib.rs"
echo 'fn main() { println!("{}", dep::one()); }' > "$SRC/src/main.rs"
printf '#[test]\nfn paths() {\n    println!("BIN={}", std::env::var("CARGO_BIN_EXE_x").unwrap());\n    println!("DIR={}", std::env::var("CARGO_MANIFEST_DIR").unwrap());\n}\n' > "$SRC/tests/it.rs"
echo 'target regenerable cache-portable' > "$SRC/.layrattributes"
printf '/target\n' > "$SRC/.gitignore"
l init p --from "$SRC" $OWNER_ARG -q >/dev/null
P=$LAYR_ROOT/projects/p/lines

cd "$P/main" || exit 1
if [ "$(id -u)" != 0 ]; then l protect main --remove >/dev/null 2>&1 || true; fi
out=$(cb "$P/main" test --workspace -- --nocapture)
has "the test reads the binary of main" "BIN=$P/main/target/debug/x" "$out"
(cd "$P/main" && l save --overlays -q)

# A line at another path builds nothing again.
l line new $OWNER_ARG w main >/dev/null 2>&1
out=$(cb "$P/w" test --workspace -- --nocapture)
no "a line at another path compiles nothing" grep -q "Compiling" <<<"$out"
has "its test reads its own binary" "BIN=$P/w/target/debug/x" "$out"
has "its test reads its own folder" "DIR=$P/w" "$out"

# A clone in another store at another path builds nothing again: the store keeps the file times
# (docs/remote-format.md), so cargo finds the restored cache fresh. One user: a root run has no owner
# of the clone's lines here.
if [ "$(id -u)" != 0 ]; then
    l remote add archive "file://$T/archive" --paper-key-out $T/paper.txt >/dev/null 2>&1
    l push archive -q >/dev/null 2>&1
    mkdir -p $T/b
    env LAYR_ROOT=$T/b/store LAYR_PAPER_KEY_FILE=$T/paper.txt $LAYR clone "file://$T/archive" p >/dev/null 2>&1
    Q=$T/b/store/projects/p/lines
    (cd $Q/main && env LAYR_ROOT=$T/b/store LAYR_PAPER_KEY_FILE=$T/paper.txt $LAYR line new far main >/dev/null 2>&1)
    out=$(cb "$Q/far" test --workspace -- --nocapture)
    no "a line of a clone in another store compiles nothing" grep -q "Compiling" <<<"$out"
    has "its test reads its own binary" "BIN=$Q/far/target/debug/x" "$out"
fi

# A file of another package of the workspace (`include_str!`) keeps its unit warm in a new line while the file has
# the same bytes there; a unit that compiles its folder in (`env!("CARGO_MANIFEST_DIR")`) builds again.
cd "$P/main" || exit 1
mkdir -p data inc/src pathy/src gen/src
echo one > data/value.txt
# The manifest ends with its [workspace] table.
printf 'members = ["inc", "pathy", "gen"]\n' >> Cargo.toml
printf '[package]\nname = "%s"\nversion = "0.1.0"\nedition = "2021"\n' inc > inc/Cargo.toml
printf '[package]\nname = "%s"\nversion = "0.1.0"\nedition = "2021"\n' pathy > pathy/Cargo.toml
printf 'pub const V: &str = include_str!("../../data/value.txt");\n#[test]\nfn v() {\n    println!("V={}", V.trim());\n}\n' > inc/src/lib.rs
printf '#[test]\nfn dir() {\n    println!("PATHY={}", env!("CARGO_MANIFEST_DIR"));\n}\n' > pathy/src/lib.rs
printf '[package]\nname = "%s"\nversion = "0.1.0"\nedition = "2021"\n' gen > gen/Cargo.toml
cat > gen/build.rs <<'EOF2'
fn main() {
    let file = format!("{}/gen.rs", std::env::var("OUT_DIR").unwrap());
    std::fs::write(&file, "pub const G: &str = \"generated\";\n").unwrap();
    println!("cargo:rustc-env=GEN_PATH={file}");
    // Without it cargo runs the script again for a package file of another time (the new line's checkout).
    println!("cargo:rerun-if-changed=build.rs");
}
EOF2
printf 'include!(env!("GEN_PATH"));\n#[test]\nfn g() {\n    println!("G={}", G);\n}\n' > gen/src/lib.rs
cb "$P/main" test --workspace --no-run >/dev/null
l add Cargo.toml Cargo.lock data inc pathy gen >/dev/null && l save -m "inc, pathy and gen" -q
l save --overlays -q
err=$(l line new $OWNER_ARG w2 main 2>&1 >/dev/null)
ok "line new says how many units it rewrote and made stale" grep -Eq "units rewritten [1-9][0-9]*, stale [1-9]" <<<"$err"
out=$(cb "$P/w2" test --workspace -- --nocapture)
no "a unit that includes a file of another package stays fresh" grep -q "Compiling inc" <<<"$out"
ok "a unit that includes a file that its build script generated builds again with its script" grep -q "Compiling gen" <<<"$out"
has "it reads the generated file" "G=generated" "$out"
has "it reads the file" "V=one" "$out"
has "a unit that compiles its folder in builds again" "Compiling pathy" "$out"
has "and names the new line" "PATHY=$P/w2/pathy" "$out"
echo two > "$P/w2/data/value.txt"
out=$(cb "$P/w2" test --workspace -- --nocapture)
has "a changed file of another package builds its unit again" "Compiling inc" "$out"
has "with the new bytes" "V=two" "$out"
# A fast-forward merge takes the line's cache: the unit that compiled the line's folder in builds again in main.
(cd "$P/w2" && l add data/value.txt >/dev/null && l save -m "value two" -q && l save --overlays -q)
has "main takes the cache of the line" "Took cache target" "$(l merge w2 2>&1)"
out=$(cb "$P/main" test --workspace -- --nocapture)
has "the unit that compiled the line's folder in builds again" "Compiling pathy" "$out"
has "and names main" "PATHY=$P/main/pathy" "$out"
has "main reads the merged bytes" "V=two" "$out"

# doctor names a line that compiles a path in.
printf '#[test]\nfn d() {\n    let _ = env!("CARGO_MANIFEST_DIR");\n}\n' > "$P/w/tests/compiled.rs"
out=$(cd "$P/w" && owned "$LAYR" retest doctor 2>&1)
has "doctor names the line that compiles a path in" "tests/compiled.rs:3: compiles a path of this folder in" "$out"
has "doctor gives the run-time form" "read it at run time with std::env::var" "$out"
finish
