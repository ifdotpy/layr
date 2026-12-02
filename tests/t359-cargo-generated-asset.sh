#!/bin/bash
# ci: macos overlayfs
. "$(dirname "$0")/lib.sh"
set -e
. "$(dirname "$0")/cache-receipt-lib.sh"

cargo_fixture
cat > build.rs <<'RS'
use std::{env, fs, path::PathBuf};

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let asset = PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("asset");
    fs::write(asset, env::current_dir().unwrap().to_str().unwrap()).unwrap();
}
RS
cat > src/main.rs <<'RS'
use std::{fs, path::Path};

fn main() {
    let asset = Path::new(env!("OUT_DIR")).join("asset");
    println!("{}", include_str!(concat!(env!("OUT_DIR"), "/asset")));
    println!("{}", fs::read_to_string(asset).unwrap());
}
RS
start_project
build_bins
eq "donor generated and opened its own asset" "$(printf '%s\n%s' "$PWD" "$PWD")" "$(target/debug/demo)"
l doctor --json > "$T/doctor.json" || test "$?" = 1
ok "doctor flags compiled-in OUT_DIR" python3 -I - "$T/doctor.json" <<'PY'
import json, sys
assert any(r['id'] == 'cargo.compiled-path' and r['warn'] and 'OUT_DIR' in r['text'] for r in json.load(open(sys.argv[1])))
PY
echo present > target/cache-witness
l save --overlays -q
l line new topic main >/dev/null
cd "$P/topic"
if [ ! -e target/cache-witness ]; then
    l doctor --json > "$T/doctor.json" || test "$?" = 1
    ok "a refused target records the generated-output reason" python3 -I - "$T/doctor.json" <<'ENDPY'
import json, sys
rows = json.load(open(sys.argv[1]))
assert any(row['id'] == 'cargo.foreign-generated-output' and '] target: ' in row['text'] for row in rows), rows
ENDPY
fi
build_bins
# Hide only this fixture's donor asset, after Cargo finishes. A stale executable can no longer
# work accidentally by opening the file in main.
asset=$(find "$P/main/target" -type f -name asset)
test -f "$asset"
mv "$asset" "$T/donor-asset"
rc=0
output=$(target/debug/demo) || rc=$?
mv "$T/donor-asset" "$asset"
eq "recipient executable can open its asset with donor hidden" 0 "$rc"
eq "producer and consumer use the destination cwd and asset" "$(printf '%s\n%s' "$PWD" "$PWD")" "$output"
finish
