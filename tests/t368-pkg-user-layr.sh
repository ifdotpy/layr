#!/bin/bash
# ci: macos
# The macOS pkg brings an older layr in ~/.local/bin (install.sh) to its version
# (packaging/macos/user-layr.sh). Layr.app, the daemon job and the shell take that copy first: before,
# an update from Layr.app left them on the old layr. A newer layr, a link and another file stay.
. "$(dirname "$0")/lib.sh"
trap cleanup EXIT
S="$(cd "$(dirname "$0")/.." && pwd)/packaging/macos/user-layr.sh"
U=$(id -un)

# fake <path> <version>: a program that prints the version line of layr.
fake() {
    mkdir -p "$(dirname "$1")"
    printf '#!/bin/sh\n[ "$1" = version ] && echo "layr version %s (abc1234 2026-12-03)"\n' "$2" > "$1"
    chmod 755 "$1"
}
fake "$T/new/layr" 0.64.0
H=$T/home
B=$H/.local/bin/layr

fake "$B" 0.63.0
OUT=$(sh "$S" "$U" "$H" "$T/new/layr")
eq 'an older layr takes the new version' 'layr version 0.64.0 (abc1234 2026-12-03)' "$("$B" version)"
has 'the script names both versions' 'updated from 0.63.0 to 0.64.0' "$OUT"
ok 'the new file can run' test -x "$B"
eq 'no temporary file stays' '' "$(ls "$H/.local/bin" | grep -v '^layr$')"

fake "$B" 0.9.10
OUT=$(sh "$S" "$U" "$H" "$T/new/layr")
eq 'a numeric compare: 0.64.0 is newer than 0.9.10' '0.64.0' "$("$B" version | awk '{ print $3 }')"

fake "$B" 0.65.0
OUT=$(sh "$S" "$U" "$H" "$T/new/layr")
eq 'a newer layr stays' '0.65.0' "$("$B" version | awk '{ print $3 }')"
has 'the script says why' 'is layr 0.65.0; it stays' "$OUT"

fake "$B" 0.64.0
ok 'the same version stays without an error' sh "$S" "$U" "$H" "$T/new/layr"

rm -f "$B"
fake "$T/dev/layr" 0.63.0
ln -s "$T/dev/layr" "$B"
ok 'a link: no error' sh "$S" "$U" "$H" "$T/new/layr"
eq 'a link stays a link to its target' "$T/dev/layr" "$(readlink "$B")"
eq 'the target of a link is not changed' '0.63.0' "$("$T/dev/layr" version | awk '{ print $3 }')"

rm -f "$B"
printf '#!/bin/sh\necho other tool\n' > "$B"
chmod 755 "$B"
OUT=$(sh "$S" "$U" "$H" "$T/new/layr")
eq 'another program named layr stays' 'other tool' "$("$B")"
has 'the script says it is not layr' 'is not layr; it stays' "$OUT"

rm -f "$B"
ok 'no layr in ~/.local/bin: no error' sh "$S" "$U" "$H" "$T/new/layr"
ok 'and no layr is made there' test ! -e "$B"

fake "$B" 0.63.0
printf '#!/bin/sh\nexit 1\n' > "$T/bad"
chmod 755 "$T/bad"
no 'a new layr without a version fails' sh "$S" "$U" "$H" "$T/bad"
eq 'and the old layr stays' '0.63.0' "$("$B" version | awk '{ print $3 }')"

ok 'the pkg postinstall runs the script' grep -q 'user-layr.sh" "$user" "$home" /usr/local/bin/layr' \
    "$(dirname "$S")/build-pkg.sh"
ok 'the pkg has the script' grep -q 'install -m 755 $D/user-layr.sh $OUT/scripts/user-layr.sh' \
    "$(dirname "$S")/build-pkg.sh"
finish
