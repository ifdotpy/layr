#!/bin/bash
# ci: macos overlayfs
# Doctor's read-only JSON diagnostics and the default Node cache location policy.
. "$(dirname "$0")/lib.sh"

sample "$T/src"
printf '[package]\nname = "cache-doctor-fixture"\nversion = "0.1.0"\nedition = "2021"\n' > "$T/src/Cargo.toml"
mkdir -p "$T/src/.cargo" "$T/src/src" "$T/src/declared"
printf '[build]\nbuild-dir = "elsewhere"\n\n[profile.dev.package."*"]\ndebug = 0\n' > "$T/src/.cargo/config.toml"
printf 'pub const ROOT: &str = env!("CARGO_MANIFEST_DIR");\n' > "$T/src/src/lib.rs"
printf '{"name":"node-cache-fixture","version":"1.0.0"}\n' > "$T/src/package.json"
printf '{}\n' > "$T/src/package-lock.json"
printf 'cache=./fixture-store\n' > "$T/src/.npmrc"
mkdir -p "$T/src/web"
printf '{"name":"lock-free-fixture","version":"1.0.0"}\n' > "$T/src/web/package.json"
printf '/target/\n/node_modules/\n/web/node_modules/\n' > "$T/src/.gitignore"
printf 'target regenerable\nnode_modules regenerable\nweb/node_modules regenerable\ndeclared regenerable\n' > "$T/src/.layrattributes"

l init doctor-project --from "$T/src" -q || exit 1
P=$LAYR_ROOT/projects/doctor-project/lines
cd "$P/main" || exit 1
l protect main --remove >/dev/null 2>&1 || true
head_before=$(l log -n 1 --format=%H)
mkdir -p node_modules/cargo-vendored
printf 'const ROOT: &str = env!("CARGO_MANIFEST_DIR");\n' > node_modules/cargo-vendored/ignored.rs
l doctor --json > "$T/doctor.json"
eq "doctor returns a warning exit code" 1 "$?"
eq "doctor does not change the line head" "$head_before" "$(l log -n 1 --format=%H)"
no "doctor does not create missing tool stores" test -e fixture-store
ok "doctor emits the expected structured findings" python3 - "$T/doctor.json" <<'PY'
import json
import sys

with open(sys.argv[1]) as source:
    rows = json.load(source)
findings = {finding["id"]: finding for finding in rows}
assert findings["core.cache-not-ignored"]["fix"]["lines"] == "/declared/"
assert findings["cargo.build-dir-outside"]["warn"]
assert findings["cargo.build-dir-outside"]["fix"]["lines"] == '[build]\nbuild-dir = "target"'
assert findings["cargo.compiled-path"]["warn"]
assert findings["cargo.compiled-path"]["text"].startswith("src/lib.rs:")
assert not any("node_modules" in finding["text"] for finding in rows if finding["id"] == "cargo.compiled-path")
assert "cargo.dependency-debuginfo" not in findings
PY

# The current path keeps its cache. An unproven tool starts cold on a new path until opted in.
mkdir -p web/node_modules
printf 'warm\n' > node_modules/example
printf 'warm\n' > web/node_modules/example
for cache in node_modules web/node_modules; do
    l overlay create "$(overlay "$cache")" --folder "$cache" --prune none --history last -q || exit 1
    ok "save the $cache cache" l save --overlays --folder "$cache" -q
done
eq "a same-path cache remains warm" warm "$(cat node_modules/example)"
ok "make a line without a portability opt-in" l line new cold main
no "the new line starts with cold Node output" test -e "$P/cold/node_modules/example"
no "the lockfile-free cache starts cold too" test -e "$P/cold/web/node_modules/example"
ok "enable explicit portability" l config cache.portable '["node_modules","web/node_modules"]'
ok "make a line with explicit portability" l line new portable main
eq "the opted-in line gets the output" warm "$(cat "$P/portable/node_modules/example" 2>/dev/null)"
eq "opt-in also permits the lockfile-free cache" warm "$(cat "$P/portable/web/node_modules/example" 2>/dev/null)"
finish
