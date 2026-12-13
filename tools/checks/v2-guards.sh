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
if [ -x v2/target/release/layr ]; then
  for pair in ":2250:2300" "status:520:560" "why:580:630" "land:950:1200" "snap:1100:1750" "fork:1200:1700" "log:850:950" "diff:750:850" "run:900:1350"; do
    IFS=':' read -r sub cap_short cap_long <<< "$pair"
    if [ -z "$sub" ]; then
      b_short=$(v2/target/release/layr -h | wc -c)
      b_long=$(v2/target/release/layr --help | wc -c)
      label="layr"
    else
      b_short=$(v2/target/release/layr "$sub" -h | wc -c)
      b_long=$(v2/target/release/layr "$sub" --help | wc -c)
      label="layr $sub"
    fi
    echo "    ${label}: -h=${b_short}B (<=${cap_short}), --help=${b_long}B (<=${cap_long})"
    test "$b_short" -le "$cap_short"
    test "$b_long" -le "$cap_long"
  done
fi

echo "==> 4. Anti-duplication & prod LOC regression budgets"
python3 - <<'PY'
import glob, pathlib, re, sys

errors = []
def check_max(label, count, limit):
    print(f"    {label}: {count} (<= {limit})")
    if count > limit:
        errors.append(f"{label}: {count} > {limit}")

def count_pat(path, pat):
    return len(re.findall(pat, pathlib.Path(path).read_text()))

check_max("protocol.rs authenticate_request calls", count_pat("v2/crates/layr-net/src/protocol.rs", r"authenticate_request\("), 2)
check_max("repo.rs INSERT INTO layers", count_pat("v2/crates/layr-core/src/repo.rs", r"INSERT INTO layers"), 3)
check_max("erofs.rs EROFS_SUPER_MAGIC_V1 refs", count_pat("v2/crates/layr-node/src/erofs.rs", r"EROFS_SUPER_MAGIC_V1"), 3)
check_max("layr-cli INSERT INTO cache_entries", sum(count_pat(p, r"INSERT INTO cache_entries") for p in glob.glob("v2/crates/layr-cli/src/**/*.rs", recursive=True)), 0)

# Per-file prod LOC budgets (lines before #[cfg(test)])
budgets = {
    "v2/crates/layr-core/src/repo.rs": 4750,
    "v2/crates/layr-core/src/repo_merge.rs": 1220,
    "v2/crates/layr-net/src/remote.rs": 2800,
    "v2/crates/layr-net/src/protocol.rs": 1850,
    "v2/crates/layr-cli/src/main.rs": 1950,
    "v2/crates/layr-cli/src/mcp.rs": 850,
    "v2/crates/layr-cli/src/cmd_vcs.rs": 2660,
    "v2/crates/layr-cli/src/cc_daemon.rs": 700,
    "v2/crates/layr-node/src/erofs.rs": 1250,
}
tot_prod = 0
for p in sorted(glob.glob("v2/crates/*/src/**/*.rs", recursive=True)):
    lines = pathlib.Path(p).read_text().splitlines()
    prod = next((i for i, l in enumerate(lines) if l.strip() == "#[cfg(test)]"), len(lines))
    tot_prod += prod
    if p in budgets:
        check_max(f"prod LOC {p}", prod, budgets[p])
check_max("total v2 prod LOC", tot_prod, 65100)

if errors:
    print("FAIL:", *errors, sep="\n  ")
    sys.exit(1)
PY

echo "==> v2-guards passed."
