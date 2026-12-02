#!/bin/bash
# ci: macos overlayfs
# A patch merges with its parent when `layr git pull` and a follow pass move main under the view of the
# overlay (docs/overlays.md section 1, "a patch is a patch"). One user.
. "$(dirname "$0")/lib.sh"
mkdir -p $T/home
if [ "$(uname -s)" = Darwin ]; then export HOME=$T/home; else export LAYR_SOCKET=$T/service.sock; fi

R=$T/remote.git; U=$T/up
git init -q --bare -b main $R
git clone -q $R $U 2>/dev/null; cd $U
seq 1 10 > lib.c
git add -A; git commit -qm base; git push -q origin main
l git clone $R gm -q >/dev/null
P=$LAYR_ROOT/projects/gm/lines
cd $P/main
l protect main --remove >/dev/null 2>&1 || true
ok "an overlay pro" l overlay create pro -q
ok "main shows pro" l overlay use pro -q
sed_inplace -e 's/^10$/ten-pro/' lib.c
ok "a patch of lib.c" l save -qam "patch"

# 1. git pull brings a change of the first line: the patch merges with it.
cd $U; sed_inplace -e 's/^1$/one-up/' lib.c; git commit -qam up1; git push -q origin main
cd $P/main
out=$(l git pull origin main 2>&1)
has "git pull merges the patch with the parent" "lib.c: merged with the parent" "$out"
eq "main has the change of the remote" one-up "$(l show head:lib.c | head -1)"
eq "pro has both" "one-up ten-pro" "$(l overlay show pro head:lib.c | sed -n '1p;$p' | paste -sd' ' -)"
eq "the folder too" "one-up ten-pro" "$(sed -n '1p;$p' lib.c | paste -sd' ' -)"
eq "the folder is clean" "" "$(l status --porcelain)"

# 2. A follow pass brings a change of the second line: the patch merges again.
l follow origin/main >/dev/null 2>&1
cd $U; git pull -q origin main 2>/dev/null; sed_inplace -e 's/^2$/two-up/' lib.c; git commit -qam up2; git push -q origin main
cd $P/main
ok "a follow pass" l follow --run
eq "main has the change of the pass" two-up "$(l show head:lib.c | sed -n 2p)"
eq "pro merged it" "two-up ten-pro" "$(l overlay show pro head:lib.c | sed -n '2p;$p' | paste -sd' ' -)"
eq "the folder too" "two-up ten-pro" "$(sed -n '2p;$p' lib.c | paste -sd' ' -)"
eq "the folder is clean after the pass" "" "$(l status --porcelain)"
l follow --remove >/dev/null 2>&1

# 3. The rebase of a patch of package.json writes the folder again: a kept install is named (install-required).
cd $U; git pull -q origin main 2>/dev/null
printf '{\n  "name": "r",\n  "version": "1.0.0",\n  "license": "MIT",\n  "private": true,\n  "main": "index.js",\n  "description": "up"\n}\n' > package.json
echo '{"name":"r","lockfileVersion":3,"packages":{"":{"name":"r","version":"1.0.0"}}}' > package-lock.json
printf 'node_modules/\n' > .gitignore; printf 'node_modules regenerable\n' > .layrattributes
git add -A; git commit -qm npm; git push -q origin main
cd $P/main
l git pull origin main >/dev/null 2>&1 || exit 1
mkdir -p node_modules && echo kept > node_modules/marker && l save --overlays -q || exit 1
sed_inplace -e 's/"up"/"pro"/' package.json
ok "a patch of package.json" l save -qam "patch the manifest"
cd $U; sed_inplace -e 's/1\.0\.0/1.0.1/' package.json; git commit -qam up3; git push -q origin main
cd $P/main
out=$(l git pull origin main 2>&1)
eq "the patch merged with the parent" '"version": "1.0.1", "description": "pro"' "$(sed -n '3p;7p' package.json | sed 's/^ *//' | paste -sd' ' -)"
has "the kept install is named" "node_modules: install required: package.json changed" "$out"
has "doctor keeps it" "recipe.install-required" "$(l doctor --json)"

finish
