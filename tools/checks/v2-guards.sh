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

echo "==> 3. CLI help & MCP compactness budget"
if [ -x v2/target/release/layr ]; then
  for pair in ":2800" "status:550" "why:700" "land:1050" "snap:1250" "fork:1400"; do
    sub="${pair%%:*}"
    cap="${pair##*:}"
    if [ -z "$sub" ]; then
      bytes=$(v2/target/release/layr -h | wc -c)
      label="layr -h"
    else
      bytes=$(v2/target/release/layr "$sub" -h | wc -c)
      label="layr $sub -h"
    fi
    echo "    ${label}: ${bytes} bytes (budget <= ${cap})"
    test "$bytes" -le "$cap"
  done
fi

echo "==> v2-guards passed."
