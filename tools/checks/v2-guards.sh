#!/usr/bin/env bash
# Anti-bloat and architectural regression guards for Layr v2.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$ROOT"

echo "==> 1. ast-grep rules & rule unit tests"
ast-grep scan v2/
ast-grep test --skip-snapshot-tests

echo "==> 2. cargo-deny dependency policy (v2/deny.toml: advisories, bans, licenses, sources)"
(cd v2 && cargo deny --locked check advisories bans licenses sources)
# cargo-deny restricts incoming edges to adapters. Check all outgoing core
# dependencies too, including renames and inactive platform dependencies.
python3 - <<'PYTHON'
import json, subprocess, sys
metadata = json.loads(subprocess.check_output([
    "cargo", "metadata", "--locked", "--no-deps", "--format-version=1", "--manifest-path", "v2/Cargo.toml",
]))
core = next(p for p in metadata["packages"] if p["name"] == "layr-core")
allowed = set(metadata["metadata"]["layers"]["layr-core"]["dependencies"])
unexpected = {d["name"] for d in core["dependencies"]} - allowed
if unexpected:
    sys.exit(f"layr-core: unlisted dependencies {sorted(unexpected)}. Keep tool-specific code in adapters.")
PYTHON

echo "==> 3. CLI help (-h and --help) compactness budget"
EXPECTED_VER="$(python3 -c 'import json, subprocess; m=json.loads(subprocess.check_output(["cargo","metadata","--locked","--no-deps","--format-version=1","--manifest-path","v2/Cargo.toml"])); print(next(p["version"] for p in m["packages"] if p["name"]=="layr-cli"))')"
LAYR_BIN="$(cargo build --manifest-path v2/Cargo.toml --locked --bin layr --message-format=json \
  | python3 -c 'import json, sys
exe = ""
for line in sys.stdin:
    msg = json.loads(line)
    if msg.get("reason") == "compiler-artifact" and msg.get("target", {}).get("name") == "layr" and msg.get("executable"):
        exe = msg["executable"]
assert exe, "cargo build did not emit layr executable"
print(exe)')"
ACTUAL_VER="$("$LAYR_BIN" --version)"
echo "    binary: ${LAYR_BIN} (${ACTUAL_VER})"
if [ "$ACTUAL_VER" != "layr ${EXPECTED_VER}" ]; then
  echo "FAIL: unexpected binary version '${ACTUAL_VER}', expected 'layr ${EXPECTED_VER}'" >&2
  exit 1
fi
for pair in ":2250:2300" "status:520:560" "why:580:630" "land:980:1220" "snap:1100:1750" "fork:1200:1780" "log:850:950" "diff:830:930" "run:900:1350"; do
  IFS=':' read -r sub cap_short cap_long <<< "$pair"
  if [ -z "$sub" ]; then
    b_short=$("$LAYR_BIN" -h | wc -c)
    b_long=$("$LAYR_BIN" --help | wc -c)
    label="layr"
  else
    b_short=$("$LAYR_BIN" "$sub" -h | wc -c)
    b_long=$("$LAYR_BIN" "$sub" --help | wc -c)
    label="layr $sub"
  fi
  echo "    ${label}: -h=${b_short}B (<=${cap_short}), --help=${b_long}B (<=${cap_long})"
  test "$b_short" -gt 0 -a "$b_short" -le "$cap_short"
  test "$b_long" -gt 0 -a "$b_long" -le "$cap_long"
done

echo "==> 4. Anti-duplication & prod LOC regression budgets (syn AST)"
cargo test --manifest-path v2/Cargo.toml --locked -p layr-run-adapters --test v2_loc_guard -- --nocapture

echo "==> v2-guards passed."
