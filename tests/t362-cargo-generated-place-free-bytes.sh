#!/bin/bash
# ci: macos overlayfs
# Build script output of a package of the line can differ at the new place although its bytes hold no path of the old
# place (a script that writes the name of its working folder), and a crate can open `env!("OUT_DIR")` at run time. A
# take at another place builds the run and its readers again (docs/cache-overlays.md, section 18.5; t363: a package out
# of the line).
. "$(dirname "$0")/lib.sh"
set -e
. "$(dirname "$0")/cache-receipt-lib.sh"

cargo_fixture
cat > build.rs <<'RS'
use std::{env, fs, path::PathBuf};

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let cwd = env::current_dir().unwrap();
    fs::write(out.join("label"), cwd.file_name().unwrap().to_str().unwrap()).unwrap();
    fs::write(out.join("asset"), "fixed").unwrap();
}
RS
cat > src/main.rs <<'RS'
use std::{fs, path::Path};

fn main() {
    println!("{}", include_str!(concat!(env!("OUT_DIR"), "/label")));
    println!("{}", fs::read_to_string(Path::new(env!("OUT_DIR")).join("asset")).unwrap());
}
RS
start_project
build_bins
eq "the donor's label and asset" "$(printf 'main\nfixed')" "$(target/debug/demo)"
l save --overlays -q
l line new topic main >/dev/null
cd "$P/topic"
build_bins
# Hide only the donor's asset: a stale executable would open it there.
asset=$(find "$P/main/target" -type f -name asset)
mv "$asset" "$T/donor-asset"
rc=0
output=$(target/debug/demo) || rc=$?
mv "$T/donor-asset" "$asset"
eq "the recipient opens its own asset" 0 "$rc"
eq "the recipient's label and asset" "$(printf 'topic\nfixed')" "$output"
finish
