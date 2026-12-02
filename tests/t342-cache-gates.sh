#!/bin/bash
# ci: canary
# Version gates of private cache formats (docs/cache-overlays.md, section 26), with this machine's cargo: a cargo in
# the tested range relocates a cache into a new line, which then builds nothing, runs its own executable with the
# donor's output hidden, and rebuilds after an edit of an input out of the package. A newer release (a shim that names
# one) is admitted the same way; a release below the floor and a pre-release are refused: the merge keeps the folder
# cold, and doctor names the operation and the pair (the merge also the rule). On a pre-release toolchain (the
# canary's next row) a shim names its release number, so the hooks run on that toolchain's output.
. "$(dirname "$0")/lib.sh"
owner_toolchain_env
[ "$(id -u)" = 0 ] && { echo "t342-cache-gates.sh (not as root): 0 passed, 0 failed"; exit 0; }
REAL_CARGO=$(rustup which cargo 2>/dev/null || command -v cargo || true)
[ -n "$REAL_CARGO" ] || { echo "FATAL: no cargo found" >&2; exit 1; }
export PATH="$(dirname "$REAL_CARGO"):$PATH"
# shim <dir> <version>: a cargo that names <version> and runs the real one.
shim() {
    mkdir -p "$1"
    printf '#!/bin/sh\n[ "$1" = -V ] && { echo "cargo %s (shim)"; exit 0; }\nexec "%s" "$@"\n' "$2" "$REAL_CARGO" > "$1/cargo"
    chmod +x "$1/cargo"
}
release_cargo
REL=$(cargo -V | cut -d' ' -f2)
echo "info: $("$REAL_CARGO" -V), named $(cargo -V)" >&2
cb() { (cd "$1" && shift && CARGO_NET_OFFLINE=true cargo "$@" 2>&1); }

SRC=$T/src
mkdir -p "$SRC/app/src" "$SRC/data"
printf '[workspace]\nmembers = ["app"]\nresolver = "2"\n' > "$SRC/Cargo.toml"
printf '[package]\nname = "gated"\nversion = "0.1.0"\nedition = "2021"\n\n[[bin]]\nname = "x"\npath = "src/main.rs"\n' > "$SRC/app/Cargo.toml"
echo 'fn main() { println!("{}", include_str!("../../data/v.txt").trim()); }' > "$SRC/app/src/main.rs"
echo one > "$SRC/data/v.txt"
printf '/target\n' > "$SRC/.gitignore"
echo 'target regenerable' > "$SRC/.layrattributes"
(cd "$SRC" && CARGO_NET_OFFLINE=true cargo generate-lockfile -q) || exit 1
l init p --from "$SRC" -q >/dev/null
P=$LAYR_ROOT/projects/p/lines
cd "$P/main" || exit 1
l protect main --remove >/dev/null 2>&1 || true
for line in floor pre newer; do l line new -q "$line" main; done
cb "$P/main" build -q >/dev/null || exit 1
ok "the cache of the build is saved" l save --overlays -q

# A cargo in the range wrote the cache and reads it: the new line takes it warm, at its own path.
l line new -q warm main
out=$(cb "$P/warm" build); rc=$?
eq "the new line builds, and compiles nothing" "0 0" "$rc $(grep -c Compiling <<<"$out")"
mv "$P/main/target" "$T/donor-target" || exit 1
eq "its executable runs with the donor's output hidden" one "$("$P/warm/target/debug/x")"
mv "$T/donor-target" "$P/main/target" || exit 1
echo two > "$P/warm/data/v.txt"
out=$(cb "$P/warm" build); rc=$?
eq "an edit of an input out of the package rebuilds the executable" "0 1 two" "$rc $(grep -c Compiling <<<"$out") $("$P/warm/target/debug/x")"
eq "a routine take writes no decision" "" "$(cd "$P/warm" && l doctor --json | grep -o 'gate\.[a-z-]*')"

# The next take, read by a cargo that names another release (a shim): below the floor and a pre-release are refused.
echo three > "$P/main/data/v.txt"
l save -qam three && cb "$P/main" build -q >/dev/null && l save --overlays -q || exit 1
for case in "floor 1.99.0 below the tested floor" "pre 1.200.0-beta.1 a pre-release"; do
    read -r line version why <<<"$case"
    shim "$T/shim-$line" "$version"
    cd "$P/$line" || exit 1
    out=$(PATH="$T/shim-$line:$PATH" l merge main 2>&1)
    echo "info: $out" >&2
    has "$line: the merge says why the cache is not taken" "Relocate cargo $REL -> $version: $why" "$out"
    no "$line: the folder takes no foreign output" test -e "$P/$line/target/debug/x"
    doctor=$(l doctor --json)
    has "$line: doctor names the refusal" "gate.unqualified-pair" "$doctor"
    has "$line: with the operation and the pair" "(Relocate cargo $REL -> $version)" "$doctor"
done

# A newer release is admitted: the take is warm.
shim "$T/shim-newer" 1.999.0
cd "$P/newer" || exit 1
PATH="$T/shim-newer:$PATH" l merge -q main >/dev/null 2>&1
out=$(PATH="$T/shim-newer:$PATH" cb "$P/newer" build); rc=$?
eq "a newer release takes the cache warm: nothing compiles" "0 0 three" "$rc $(grep -c Compiling <<<"$out") $("$P/newer/target/debug/x")"
eq "and writes no decision" "" "$(l doctor --json | grep -o 'gate\.[a-z-]*')"
finish
