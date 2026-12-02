#!/bin/bash
# ci: macos overlayfs
# Truthful outcomes of a build by hand (`layr retest prune`) and the decision journal (round 063 synthesis #1, #4):
# - a sweep command without build messages builds and removes nothing: "sweep skipped", exit 1;
# - a pnpm frozen install that refuses the lockfile fails with exit 1 (red team #2);
# - a line that takes its cache writes no journal row.
. "$(dirname "$0")/lib.sh"
skip_in_check_sandbox "its cache worker runs cargo with the OS home"
owner_toolchain_env

if [ "$(id -u)" = 0 ]; then
    OWN=${SUDO_USER:-layr-u1}
    [ "$OWN" = root ] && OWN=layr-u1
    id $OWN >/dev/null 2>&1 || useradd -m $OWN
    chmod 755 $T $LAYR_ROOT
    cp "$LAYR" "$T/layr" && chmod 755 "$T/layr" && LAYR=$T/layr
    owner_cargo "$OWN" || exit 1
    OWN_HOME=$(getent passwd $OWN | cut -d: -f6)
    install -d -m 700 -o "$OWN" "$T/owner-tmp" || exit 1
    owned() { runuser -u "$OWN" -- env TMPDIR="$T/owner-tmp" PATH="$OWN_HOME/.cargo/bin:$PATH" "$@"; }
    OWNER_ARG="--owner $OWN"
else
    REAL_CARGO=$(rustup which cargo 2>/dev/null || command -v cargo || true)
    [ -n "$REAL_CARGO" ] || { echo "FATAL: no cargo found" >&2; exit 1; }
    export PATH="$(dirname "$REAL_CARGO"):$PATH"
    owned() { "$@"; }
    OWNER_ARG=""
fi

SRC=$T/src
mkdir -p "$SRC/src"
sweep() { # sweep <TOML list>: the sweep list of the project
    printf '[package]\nname = "outcome"\nversion = "0.1.0"\nedition = "2021"\n\n[workspace]\n\n[workspace.metadata.layr-retest]\nsweep = %s\n' "$1" > Cargo.toml
}
(cd "$SRC" && sweep '[["metadata", "--no-deps", "--format-version", "1"]]')
printf 'pub fn a() -> i32 {\n    1\n}\n' > "$SRC/src/lib.rs"
echo 'target regenerable' > "$SRC/.layrattributes"
printf '/target\n' > "$SRC/.gitignore"
l init p --from "$SRC" $OWNER_ARG -q >/dev/null || exit 1
P=$LAYR_ROOT/projects/p/lines
cd "$P/main" || exit 1
l protect main --remove >/dev/null 2>&1 || true
owned env CARGO_NET_OFFLINE=true cargo build -q 2>/dev/null || exit 1

# 1. Round 063 observe: `cargo metadata` succeeds but names no build output. Before, "pruned with cargo, freed 0.0 MB".
out=$(owned "$LAYR" retest prune target 2>&1); rc=$?
eq "a sweep that did not run fails the prune" 1 "$rc"
has "it says the sweep was skipped" "built with cargo; sweep skipped, nothing removed" "$out"
no "it does not claim a prune" sh -c 'echo "$1" | grep -q "pruned with"' _ "$out"

# An empty sweep list builds and sweeps nothing: a prune is not configured, a sweep leaves the folder.
sweep '[]'
out=$(owned "$LAYR" retest prune target 2>&1); rc=$?
eq "a prune with an empty sweep list fails" 1 "$rc"
has "it is not configured" "no command in a \`sweep\` list" "$out"
has "a sweep with an empty list leaves the folder" "target: no sweep command; left as is" "$(owned "$LAYR" retest sweep 2>&1)"
sweep '[["build", "--examples"]]'
has "a sweep whose commands name no output skips" "target: sweep skipped: no output named" "$(owned "$LAYR" retest sweep 2>&1)"

# 2. A line that takes the saved cache writes nothing to the journal.
(cd "$P/main" && sweep '[["build"]]' && l add Cargo.toml && l save -m "build sweep" -q) || exit 1
out=$(owned "$LAYR" retest prune target 2>&1); rc=$?
eq "a prune whose sweep runs succeeds" 0 "$rc"
has "it prunes" "pruned with cargo" "$out"
# A sweep command that names the same message format itself prunes the same way.
sweep '[["build", "--message-format=json-render-diagnostics"]]'
out=$(owned "$LAYR" retest prune target 2>&1); rc=$?
eq "a sweep command with the same message format succeeds" 0 "$rc"
has "and prunes" "pruned with cargo" "$out"
sweep '[["build"]]' # as saved
ok "save the cache" l save --overlays -q
journal=$LAYR_ROOT/projects/p/meta/cache-journal.json
before=$(cat "$journal" 2>/dev/null)
ok "a new line takes the cache" l line new $OWNER_ARG topic main
eq "a routine take writes no decision" "$before" "$(cat "$journal" 2>/dev/null)"
# Doctor shows a decision only while its overlay is the one it was made in: an overlay removed and made again under
# the same name has another root, and the old decision stays hidden from the new overlay's readers. A decision without
# an overlay is shown to nobody. (t120 shows a decision of the line's own overlay.)
l line list --json > "$T/lines.json"
python3 - "$T/lines.json" "$journal" "$TG" <<'PY'
import json, sys, time
line = next(l["id"] for l in json.load(open(sys.argv[1])) if l["name"] == "main")
row = lambda overlay, root, cause: {"line": line, "folder": "target", "overlay": overlay, "overlay_root": root,
    "op": "warm", "adapter": "cargo", "action": "not-built", "restore": "not-needed", "cause": cause, "count": 1,
    "at": int(time.time() * 1000)}
json.dump([row(sys.argv[3], "0" * 32, "build.failed"), row(None, None, "build.timed-out")], open(sys.argv[2], "w"))
PY
l doctor --json > "$T/d2.json"
ok "doctor hides the decision of another overlay of that name, and one without an overlay" python3 - "$T/d2.json" <<'PY'
import json, sys
ids = [r["id"] for r in json.load(open(sys.argv[1]))]
assert "build.timed-out" not in ids and "build.failed" not in ids, ids
PY

# 3. Round 063 red team #2: pnpm refuses a lockfile that does not match package.json. Before, "skipped", exit 0.
if command -v pnpm >/dev/null; then
    mkdir -p "$T/pnpm-src/packages/one" "$T/pnpm-src/packages/two"
    cd "$T/pnpm-src" || exit 1
    for p in one two; do
        printf '{"name":"%s","version":"1.0.0","main":"index.js"}\n' "$p" > "packages/$p/package.json"
        printf 'module.exports = "%s";\n' "$p" > "packages/$p/index.js"
    done
    printf 'storeDir: %s\nregistry: http://127.0.0.1:9/\n' "$T/pnpm-store" > pnpm-workspace.yaml
    printf '{"name":"frozen","version":"1.0.0","private":true,"dependencies":{"one":"file:./packages/one"}}\n' > package.json
    printf 'node_modules/\n' > .gitignore
    echo 'node_modules regenerable' > .layrattributes
    pnpm install --lockfile-only --offline --reporter=silent >/dev/null 2>&1 || pnpm install --lockfile-only --reporter=silent
    l init q --from "$T/pnpm-src" $OWNER_ARG -q >/dev/null || exit 1
    cd "$LAYR_ROOT/projects/q/lines/main" || exit 1
    l protect main --remove >/dev/null 2>&1 || true
    if [ "$(id -u)" = 0 ]; then mkdir -p "$T/pnpm-store" && chown $OWN "$T/pnpm-store"; fi
    ok "pnpm installs the line's modules" owned pnpm install --offline --frozen-lockfile --reporter=silent
    printf '{"name":"frozen","version":"1.0.0","private":true,"dependencies":{"one":"file:./packages/one","two":"file:./packages/two"}}\n' > package.json
    out=$(owned "$LAYR" retest prune node_modules --adapter pnpm 2>&1); rc=$?
    eq "a frozen install that refuses the lockfile fails the prune" 1 "$rc"
    has "it names the install" "not built with pnpm: pnpm install" "$out"
    no "nothing was installed" test -e node_modules/two
else
    echo "pnpm not installed: red team #2 case skipped"
fi

finish
