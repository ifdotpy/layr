#!/bin/bash
# ci: overlayfs
# A -> B -> A over two rust toolchains (docs/cache-overlays.md, sections 3 and 26): a toolchain file in the line selects
# the compiler, and the key part `toolchain` (`rustc -vV`) selects a cache by it. (1) A line whose kept output was saved
# under B and that goes back to A takes main's cache of A at the next merge, and builds nothing. (2) After main saved
# under A and then under B (`history=last`), a new line that selects A again still finds main's cache of A.
. "$(dirname "$0")/lib.sh"
owner_toolchain_env
[ "$(id -u)" = 0 ] && { echo "t364-cargo-toolchain-switch-back.sh (not as root): 0 passed, 0 failed"; exit 0; }
A=1.100.0 B=1.100.1
for v in $A $B; do
    rustup toolchain list | grep -q "^$v-" || { echo "t364-cargo-toolchain-switch-back.sh (no toolchain $v): 0 passed, 0 failed"; exit 0; }
done
# The toolchain file decides, through rustup's proxies.
unset RUSTUP_TOOLCHAIN
export PATH="$(dirname "$(command -v rustup)"):$PATH"
cb() { (cd "$1" && shift && CARGO_NET_OFFLINE=true cargo "$@" 2>&1); }
use() { printf '[toolchain]\nchannel = "%s"\nprofile = "minimal"\n' "$2" > "$1/rust-toolchain.toml"; }
compiled() { grep -c Compiling <<<"$1"; }

SRC=$T/src
mkdir -p "$SRC/src"
printf '[package]\nname = "tc"\nversion = "0.1.0"\nedition = "2021"\n\n[workspace]\n' > "$SRC/Cargo.toml"
echo 'fn main() { println!("one"); }' > "$SRC/src/main.rs"
use "$SRC" $A
printf '/target\n' > "$SRC/.gitignore"
echo 'target regenerable' > "$SRC/.layrattributes"
(cd "$SRC" && CARGO_NET_OFFLINE=true cargo generate-lockfile -q) || exit 1
l init p --from "$SRC" -q >/dev/null
P=$LAYR_ROOT/projects/p/lines
cd "$P/main" || exit 1
l protect main --remove >/dev/null 2>&1 || true
cb "$P/main" build -q >/dev/null || exit 1
ok "main saves its cache under A" l save --overlays -q

# (1) The topic builds under B and saves, then goes back to A: its kept output is recorded under B.
l line new -q topic main
cd "$P/topic" || exit 1
use "$P/topic" $B
l save -qam "toolchain B" && cb "$P/topic" build -q >/dev/null && l save --overlays -q || exit 1
use "$P/topic" $A
l save -qam "toolchain A again" || exit 1
cd "$P/main" || exit 1
echo 'fn main() { println!("two"); }' > "$P/main/src/main.rs"
l save -qam two && cb "$P/main" build -q >/dev/null && l save --overlays -q || exit 1
cd "$P/topic" || exit 1
l merge -q main >/dev/null 2>&1
out=$(cb "$P/topic" build); rc=$?
eq "the topic takes main's cache of A, and builds nothing" "0 0 two" "$rc $(compiled "$out") $("$P/topic/target/debug/tc")"

# (2) In a project of its own (no other line holds a cache of A): main saves under A, then under B (`history=last`), then
# goes back to A. A new line finds main's cache of A.
l init q --from "$SRC" -q >/dev/null
Q=$LAYR_ROOT/projects/q/lines
cd "$Q/main" || exit 1
l protect main --remove >/dev/null 2>&1 || true
cb "$Q/main" build -q >/dev/null && l save --overlays -q || exit 1
use "$Q/main" $B
# Only B's units in the folder: its save holds no output of A.
l save -qam "main: toolchain B" && cb "$Q/main" clean -q -p tc && cb "$Q/main" build -q >/dev/null && l save --overlays -q || exit 1
l gc -q >/dev/null 2>&1
use "$Q/main" $A
l save -qam "main: toolchain A again" || exit 1
l line new -q back main
out=$(cb "$Q/back" build); rc=$?
eq "a new line under A again builds nothing" "0 0 one" "$rc $(compiled "$out") $("$Q/back/target/debug/tc" 2>/dev/null)"
finish
