#!/bin/bash
# ci: macos
# `layr store list` finds the stores of the user: LAYR_ROOT, the default store, and LAYR_ROOT in the launchd agents
# (XML and binary plists). It marks the store of the process and a store that a `layr daemon` agent serves. A program
# without the LAYR_ROOT of the shell (Layr.app opened from Finder) uses it to find the store of the daemon.
. "$(dirname "$0")/lib.sh"
[ "$(id -u)" != 0 ] || { echo "$(basename "$0") (not as root): 0 passed, 0 failed"; exit 0; }
trap cleanup EXIT
sample "$T/src"

ok 'the daemon store' env LAYR_ROOT="$T/served" "$LAYR" init p --from "$T/src" -q
ok 'a second project' env LAYR_ROOT="$T/served" "$LAYR" init q --from "$T/src" -q
ok 'the store of a job' env LAYR_ROOT="$T/job" "$LAYR" init p --from "$T/src" -q
mkdir -p "$T/home/Library/LaunchAgents" "$T/plain"

# agent <label> <store> <command>: an agent like the one that `layr init` and the jobs write.
agent() {
    cat > "$T/home/Library/LaunchAgents/$1.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>EnvironmentVariables</key>
	<dict>
		<key>LAYR_ROOT</key>
		<string>$2</string>
	</dict>
	<key>Label</key>
	<string>$1</string>
	<key>ProgramArguments</key>
	<array>
		<string>/bin/sh</string>
		<string>-c</string>
		<string>$3</string>
	</array>
</dict>
</plist>
EOF
}
agent ws.layr.daemon "$T/served" 'exec "$HOME/.local/bin/layr" daemon &gt;&gt;"$HOME/Library/Logs/layr-daemon.log" 2&gt;&amp;1'
agent ws.layr.approve "$T/job" 'exec /bin/bash on-change.sh layr cloud 60'
agent ws.layr.plain "$T/plain" 'exec /bin/true'
ok 'a binary plist' plutil -convert binary1 "$T/home/Library/LaunchAgents/ws.layr.approve.plist"
echo '<plist><dict><key>Label</key><string>other</string></dict></plist>' > "$T/home/Library/LaunchAgents/other.plist"

LIST=$(env -u LAYR_ROOT HOME="$T/home" "$LAYR" store list --json)
ok 'store list --json succeeds' test -n "$LIST"
field() { # field <store> <python expression of s>
    python3 -c 'import json, sys
s = next(s for s in json.loads(sys.argv[1]) if s["path"] == sys.argv[2])
print(eval(sys.argv[3]))' "$LIST" "$(cd "$1" && pwd -P)" "$2"
}
eq 'the daemon store has two projects' 2 "$(field "$T/served" 's["projects"]')"
eq 'the daemon serves its store' True "$(field "$T/served" 's["daemon"]')"
eq 'the daemon agent is a source' "['launchd ws.layr.daemon']" "$(field "$T/served" 's["sources"]')"
eq 'a binary plist names its store' "['launchd ws.layr.approve']" "$(field "$T/job" 's["sources"]')"
eq 'a job is not a daemon' False "$(field "$T/job" 's["daemon"]')"
eq 'a folder that is not a store has no project count' "(False, None)" "$(field "$T/plain" 's["store"], s["projects"]')"
eq 'without LAYR_ROOT the default store is first and current' "True ['default'] False" \
    "$(python3 -c 'import json, sys; s = json.loads(sys.argv[1])[0]
print(s["path"].endswith("/home/Library/Application Support/layr") and s["current"], s["sources"], s["store"])' "$LIST")"
eq 'the daemon store comes right after the current store' "$(cd "$T/served" && pwd -P)" \
    "$(python3 -c 'import json, sys; print(json.loads(sys.argv[1])[1]["path"])' "$LIST")"

LIST=$(LAYR_ROOT="$T/served" HOME="$T/home" "$LAYR" store list --json)
eq 'LAYR_ROOT is current, and one entry has both sources' "(True, ['LAYR_ROOT', 'launchd ws.layr.daemon'])" \
    "$(field "$T/served" 's["current"], s["sources"]')"
TEXT=$(LAYR_ROOT="$T/served" HOME="$T/home" "$LAYR" store list)
has 'the text marks the current store and the daemon' "* $(cd "$T/served" && pwd -P)	2 projects, daemon" "$TEXT"
no 'store list takes no path' l store list "$T/served"
no 'store remove takes no --json' l store remove --json "$T/plain"
ok 'the plain folder stays' test -d "$T/plain"
finish
