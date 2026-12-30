#!/usr/bin/env bash
# Anti-bloat and architectural regression guards for Layr.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$ROOT"

echo "==> 1. ast-grep rules & rule unit tests"
ast-grep scan --no-ignore dot --no-ignore hidden --no-ignore vcs crates/
ast-grep test --skip-snapshot-tests
python3 - <<'PYTHON'
import pathlib, re, sys

bad_ignores = [
    str(p) for p in sorted(pathlib.Path("crates").rglob("*.rs"))
    if re.search(r"(//|/\*)[^\n]*ast-grep-ignore", p.read_text(errors="ignore"))
]
if bad_ignores:
    sys.exit(f"ast-grep-ignore comments are forbidden under crates/: {bad_ignores}")

def yaml_files(root):
    return sorted(p for p in pathlib.Path(root).rglob("*") if p.is_file() and p.suffix in {".yml", ".yaml"})

def parse_ids(path):
    docs = re.split(r"(?m)^---\s*$", path.read_text())
    ids = []
    for doc in docs:
        if not doc.strip():
            continue
        m = re.search(r"(?m)^id:\s*([^\s#]+)", doc)
        ids.append(m.group(1).strip("'\"") if m else None)
    return ids

def doc_has_nonempty_invalid(doc):
    lines = doc.splitlines()
    for i, line in enumerate(lines):
        if re.match(r"^invalid:\s*$", line):
            for nxt in lines[i + 1:]:
                if not nxt.strip() or nxt.lstrip().startswith("#"):
                    continue
                return nxt.startswith((" ", "\t", "-")) and nxt.lstrip().startswith("-")
            return False
        if re.match(r"^invalid:\s*\[.+\]", line):
            return True
    return False

rule_ids, test_ids, bad_tests = set(), set(), []
for p in yaml_files("tools/ast-grep"):
    rids = parse_ids(p)
    if not rids or any(r is None for r in rids):
        sys.exit(f"ast-grep rule document missing top-level id: {p}")
    rule_ids.update(rids)
for p in yaml_files("tools/ast-grep-tests"):
    docs = [d for d in re.split(r"(?m)^---\s*$", p.read_text()) if d.strip()]
    if not docs:
        sys.exit(f"ast-grep test file empty: {p}")
    for doc in docs:
        m = re.search(r"(?m)^id:\s*([^\s#]+)", doc)
        if not m:
            sys.exit(f"ast-grep test document missing top-level id: {p}")
        test_ids.add(m.group(1).strip("'\""))
        if not doc_has_nonempty_invalid(doc):
            bad_tests.append(str(p))
if rule_ids != test_ids:
    sys.exit(f"ast-grep 1:1 rule/test id mismatch: missing_tests={sorted(rule_ids - test_ids)}, orphan_tests={sorted(test_ids - rule_ids)}")
if bad_tests:
    sys.exit(f"ast-grep tests missing non-empty invalid cases: {bad_tests}")
PYTHON

echo "==> 2. cargo-deny dependency policy (deny.toml: advisories, bans, licenses, sources)"
cargo deny --locked check advisories bans licenses sources
# cargo-deny restricts incoming edges to adapters. Check all outgoing core
# dependencies too, including renames and inactive platform dependencies.
python3 - <<'PYTHON'
import json, subprocess, sys
metadata = json.loads(subprocess.check_output([
    "cargo", "metadata", "--locked", "--no-deps", "--format-version=1",
]))
core = next(p for p in metadata["packages"] if p["name"] == "layr-core")
layer_meta = metadata["metadata"]["layers"]["layr-core"]
allowed_prod = set(layer_meta["dependencies"])
allowed_dev = set(layer_meta.get("dev_dependencies", []))
unexpected_prod = {d["name"] for d in core["dependencies"] if d["kind"] != "dev"} - allowed_prod
unexpected_dev = {d["name"] for d in core["dependencies"] if d["kind"] == "dev"} - (allowed_prod | allowed_dev)
if unexpected_prod:
    sys.exit(f"layr-core: unlisted production dependencies {sorted(unexpected_prod)}. Keep tool-specific code in adapters.")
if unexpected_dev:
    sys.exit(f"layr-core: unlisted dev dependencies {sorted(unexpected_dev)}.")
reqwest_users = sorted(
    p["name"] for p in metadata["packages"]
    if p["name"] != "layr-net" and any(d["name"] == "reqwest" for d in p["dependencies"])
)
if reqwest_users:
    sys.exit(f"Only layr-net may depend on reqwest (single metered HTTP gateway); found in: {reqwest_users}")
PYTHON

echo "==> 3. CLI help (-h and --help) compactness budget"
EXPECTED_VER="$(python3 -c 'import json, subprocess; m=json.loads(subprocess.check_output(["cargo","metadata","--locked","--no-deps","--format-version=1"])); print(next(p["version"] for p in m["packages"] if p["name"]=="layr-cli"))')"
LAYR_BIN="$(cargo build --locked --bin layr --message-format=json \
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
cargo test --locked -p layr-run-adapters --test v2_loc_guard -- --nocapture

echo "==> v2-guards passed."
