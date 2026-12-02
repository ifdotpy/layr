#!/bin/bash
# ci: macos macos-plain overlayfs canary-npm-floor
# Round 063 red team #1: an npm warm whose package.json names a package that the lockfile lacks. `npm install` would
# resolve against package.json, the line's lockfile would be put back, and the saved modules would not match it.
# The npm warm checks the pair with `npm ci --dry-run` first: it refuses, changes nothing, and `layr retest prune`
# exits 1 (a follow build records the refusal in the journal that doctor shows, t120 checks that path). A step that
# changes package.json fails and puts the folder and the file back.
. "$(dirname "$0")/lib.sh"
command -v npm >/dev/null || { echo "SKIP: no npm"; exit 0; }

owner_args=()
owned() { "$@"; }
if [ "$(id -u)" = 0 ]; then
    # Hooks skip root-owned lines. Use an isolated owner, as the other adapter integration tests do.
    OWN=layr-npm-lock
    id "$OWN" >/dev/null 2>&1 || useradd -m "$OWN"
    chmod 755 "$T" "$LAYR_ROOT"
    cp "$LAYR" "$T/layr" && chmod 755 "$T/layr" && LAYR=$T/layr
    owner_args=(--owner "$OWN")
    owned() { runuser -u "$OWN" -- env PATH="$PATH" "$@"; }
fi
mkdir -p "$T/src/packages/one" "$T/src/packages/two" "$T/npm-cache"
if [ "$(id -u)" = 0 ]; then chown "$OWN" "$T/npm-cache"; fi
for p in one two; do
    printf '{"name":"%s","version":"1.0.0","main":"index.js"}\n' "$p" > "$T/src/packages/$p/package.json"
    printf 'module.exports = "%s";\n' "$p" > "$T/src/packages/$p/index.js"
done
manifest() { # manifest <dependencies> [<scripts>]
    printf '{"name":"lock-check","version":"1.0.0","private":true,"dependencies":{%s}%s}\n' "$1" "${2:+,\"scripts\":{$2\}}" > package.json
}
ONE='"one":"file:./packages/one"'
TWO='"two":"file:./packages/two"'
printf 'cache=%s/npm-cache\noffline=true\nregistry=http://127.0.0.1:9/\naudit=false\nfund=false\n' "$T" > "$T/src/.npmrc"
printf 'node_modules/\n' > "$T/src/.gitignore"
echo 'node_modules regenerable' > "$T/src/.layrattributes"
(cd "$T/src" && manifest "$ONE" && npm install --package-lock-only --loglevel=error >/dev/null) || exit 1
cp -R "$T/src" "$T/alone"
l init npm-lock --from "$T/src" ${owner_args[@]+"${owner_args[@]}"} -q >/dev/null || exit 1
P=$LAYR_ROOT/projects/npm-lock/lines
cd "$P/main" || exit 1
l protect main --remove >/dev/null 2>&1 || true
ok "npm installs the line's modules" owned npm install --loglevel=error
cp package-lock.json "$T/lock"

# 1. package.json gains `two`, the lockfile does not.
manifest "$ONE,$TWO"
out=$(owned "$LAYR" retest prune node_modules --adapter npm 2>&1); rc=$?
eq "a prune with a lockfile that does not match package.json fails" 1 "$rc"
has "nothing was changed" "nothing to put back" "$out"
no "nothing was installed" test -e node_modules/two
ok "the lockfile keeps its bytes" cmp package-lock.json "$T/lock"

if [[ "$out" == *"Check npm"* ]]; then
    has "the gate refuses an unsafe or unknown npm before running ci" "not built with npm: Check npm" "$out"
    ok "the existing package stays" test -e node_modules/one/index.js
    finish
    exit $?
fi
has "the refusal names the check" "not built with npm: npm ci --prefix=. --usage=false --dry-run" "$out"

# 2. With a matching lockfile, a step that changes package.json (its own postinstall) fails: the folder and the file go
#    back, and the copy of the folder is not retired before that.
owned npm install --package-lock-only --loglevel=error >/dev/null
echo 'require("fs").appendFileSync("package.json", " ");' > touch-manifest.js
manifest "$ONE,$TWO" '"postinstall":"node touch-manifest.js"'
owned npm install --package-lock-only --loglevel=error >/dev/null
cp package.json "$T/manifest"
out=$(owned "$LAYR" retest prune node_modules --adapter npm 2>&1); rc=$?
eq "a prune whose step changes package.json fails" 1 "$rc"
has "the failure names the changed file" "package.json changed during the step" "$out"
ok "package.json is put back" cmp package.json "$T/manifest"
no "the folder is put back" test -e node_modules/two

# 3. Without the script the prune installs `two`, keeps the lockfile's bytes, and exits 0.
manifest "$ONE,$TWO"
owned npm install --package-lock-only --loglevel=error >/dev/null
cp package-lock.json "$T/lock2"
out=$(owned "$LAYR" retest prune node_modules --adapter npm 2>&1); rc=$?
eq "a prune with a matching lockfile succeeds" 0 "$rc"
has "it says so" "pruned with npm" "$out"
eq "the new package is there" two "$(node -e 'console.log(require("two"))')"
ok "the lockfile keeps its bytes" cmp package-lock.json "$T/lock2"
ok "the line saves its cache" l save --overlays --folder node_modules -q

# 4. Outside every line: the same check and exit status.
cd "$T/alone" || exit 1
if [ "$(id -u)" = 0 ]; then chown -R "$OWN" "$T/alone"; fi
owned npm install --loglevel=error >/dev/null
manifest "$ONE,$TWO"
out=$(owned "$LAYR" retest prune node_modules --adapter npm 2>&1); rc=$?
eq "outside a line the refusal fails too" 1 "$rc"
has "it names the check" "npm ci --prefix=. --usage=false --dry-run" "$out"
no "nothing was installed outside the line" test -e node_modules/two
finish
