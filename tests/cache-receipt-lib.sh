# Shared fixtures for the cache receipt integration tests. Source lib.sh first.
P=$LAYR_ROOT/projects/p/lines
mkdir -p "$T/src"
cd "$T/src"

start_project() {
    l init p --from "$T/src" -q >/dev/null
    cd "$P/main"
    l protect main --remove >/dev/null
}

portable_output() {
    echo 'out regenerable cache-portable' > .layrattributes
    echo 'out/' > .gitignore
}

make_link_fixture() {
    portable_output
    echo left > left
    echo right > right
    ln -s left active
    printf 'out/result: active\n\tcp active $@\n' > Makefile
}

cargo_fixture() {
    unset CARGO_TARGET_DIR CARGO_BUILD_TARGET_DIR CARGO_BUILD_BUILD_DIR
    export CARGO_NET_OFFLINE=true
    mkdir -p src
    printf '[package]\nname = "demo"\nversion = "0.1.0"\nedition = "2021"\n' > Cargo.toml
    echo 'target regenerable' > .layrattributes
    printf 'target/\nCargo.lock\n' > .gitignore
}

mtime_ns() {
    python3 -I -c 'import os,sys; print(os.lstat(sys.argv[1]).st_mtime_ns)' "$1"
}

# Cargo's public build messages distinguish individual binaries even within one package.
build_bins() {
    cargo build --bins --offline --message-format=json > "$T/build.json"
}

bin_freshness() {
    python3 -I - "$T/build.json" <<'PY'
import json, sys
bins = {}
with open(sys.argv[1]) as stream:
    for line in stream:
        event = json.loads(line)
        if event['reason'] == 'compiler-artifact' and 'bin' in event['target']['kind']:
            bins[event['target']['name']] = 'fresh' if event['fresh'] else 'built'
for name in sorted(bins):
    print(name, bins[name])
PY
}

cargo_link_fixture() {
    cargo_fixture
    mkdir -p src/bin
    echo left > left.txt
    echo right > right.txt
    ln -s left.txt active.txt
    echo 'fn main() { print!("{}", include_str!("../active.txt")); }' > src/main.rs
}
