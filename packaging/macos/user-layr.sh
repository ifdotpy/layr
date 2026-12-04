#!/bin/sh
# user-layr.sh <user> <home> <layr>: the installer's postinstall runs it after it put <layr> in
# /usr/local/bin. The install script (install.sh) puts layr in ~/.local/bin, and Layr.app, the
# daemon job and the shell take that copy first. Without this step an update from Layr.app (the pkg)
# left them on the old version: 0.63.0 in ~/.local/bin after the 0.64.0 pkg (2026-12-04).
#
# It replaces ~/.local/bin/layr of <user> with <layr> only when that file is a layr of an older
# version. It keeps a newer layr (a build of a developer), a symbolic link, and any other file.
# It writes as <user> (with sudo when it runs as root), and a rename puts the new file in place.
set -u
user=$1 home=$2 new=$3
dest=$home/.local/bin/layr

as_user() {
    if [ "$(id -u)" = 0 ]; then sudo -u "$user" "$@"; else "$@"; fi
}

# The version that `layr version` prints: "layr version 0.64.0 (42d7190 2026-12-03)".
version() {
    as_user "$1" version 2>/dev/null | awk '$1 == "layr" && $2 == "version" { print $3; exit }'
}

# newer <a> <b>: version <a> is newer than version <b>.
newer() {
    [ "$1" != "$2" ] &&
        [ "$(printf '%s\n%s\n' "$1" "$2" | sort -t. -k1,1n -k2,2n -k3,3n | tail -n 1)" = "$1" ]
}

[ -f "$dest" ] && [ ! -L "$dest" ] || exit 0
have=$(version "$dest")
want=$(version "$new")
if [ -z "$have" ]; then
    echo "layr: $dest is not layr; it stays"
    exit 0
fi
if [ -z "$want" ]; then
    echo "layr: $new prints no version; $dest stays" >&2
    exit 1
fi
newer "$want" "$have" || { echo "layr: $dest is layr $have; it stays"; exit 0; }
tmp=$dest.new.$$
if as_user /bin/cp "$new" "$tmp" && as_user /bin/chmod 755 "$tmp" && as_user /bin/mv -f "$tmp" "$dest"; then
    echo "layr: $dest updated from $have to $want"
else
    as_user /bin/rm -f "$tmp"
    echo "layr: $dest could not be updated; it stays layr $have" >&2
    exit 1
fi
