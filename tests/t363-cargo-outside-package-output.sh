#!/bin/bash
# ci: macos overlayfs
# A registry or git dependency runs its build script in its package folder in Cargo Home, the same for every line. At a
# new place its run and the units that read the run's output stay when that output holds no byte of the old place, and
# build again when it does (docs/cache-overlays.md, section 18.5). A path dependency out of the line has no such folder:
# it builds again (t362: a package of the line).
. "$(dirname "$0")/lib.sh"
set -e
. "$(dirname "$0")/cache-receipt-lib.sh"

# A package whose build script writes `$2` (Rust) into OUT_DIR, which its library includes: a git repository.
package() {
    mkdir -p "$T/ext/$1/src"
    printf '[package]\nname = "%s"\nversion = "0.1.0"\nedition = "2021"\n' "$1" > "$T/ext/$1/Cargo.toml"
    cat > "$T/ext/$1/build.rs" <<RS
fn main() {
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    std::fs::write(out.join("value"), $2).unwrap();
}
RS
    printf 'pub const VALUE: &str = include_str!(concat!(env!("OUT_DIR"), "/value"));\n' > "$T/ext/$1/src/lib.rs"
    git -C "$T/ext/$1" init -q
    git -C "$T/ext/$1" add -A
    git -C "$T/ext/$1" commit -qm "$1"
}
# `<package> fresh|built` for each library of the last build.
libraries() {
    python3 -I - "$T/build.json" <<'PY'
import json, sys
for line in open(sys.argv[1]):
    event = json.loads(line)
    if event['reason'] == 'compiler-artifact' and event['target']['kind'] == ['lib']:
        print(event['target']['name'], 'fresh' if event['fresh'] else 'built')
PY
}

cargo_fixture
# Cargo Home of this test: git checkouts land there, not in the user's.
export CARGO_HOME=$T/cargo-home
package fixed '"fixed"'
package placed 'out.to_str().unwrap()'
package local '"local"'
cat >> Cargo.toml <<TOML

[dependencies]
fixed = { git = "file://$T/ext/fixed" }
placed = { git = "file://$T/ext/placed" }
local = { path = "$T/ext/local" }
TOML
cat > src/main.rs <<'RS'
fn main() {
    println!("{} {}", fixed::VALUE, local::VALUE);
    println!("{}", placed::VALUE);
}
RS
start_project
# The local git repositories are fetched once; then cargo is offline again.
CARGO_NET_OFFLINE=false cargo fetch -q
build_bins
has "the donor's placed output names its place" "$P/main/target" "$(target/debug/demo)"
l save --overlays -q
l line new topic main >/dev/null
cd "$P/topic"
build_bins
eq "a git dependency without old-place bytes stays; one with them and a path dependency build again" \
    "$(printf 'fixed fresh\nlocal built\nplaced built')" "$(libraries | sort)"
output=$(target/debug/demo)
eq "the kept output" "fixed local" "$(echo "$output" | head -1)"
has "the rebuilt output names the new place" "$P/topic/target" "$(echo "$output" | tail -1)"
finish
