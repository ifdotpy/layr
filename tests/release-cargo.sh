#!/bin/bash
# release-cargo.sh <folder>: when this machine's cargo names a pre-release (`cargo 1.101.0-beta.4`), writes
# <folder>/cargo, which names its release number for `-V` and runs that cargo for everything else, and prints <folder>;
# else prints nothing. The gates admit releases only (docs/cache-overlays.md, section 26): with this shim first on
# PATH, the canary's next rows (beta, nightly) run the cache hooks on a pre-release's output.
real=$(rustup which cargo 2>/dev/null || command -v cargo) || exit 1
version=$("$real" -V | cut -d' ' -f2)
case $version in *-*) ;; *) exit 0 ;; esac
mkdir -p "$1" || exit 1
printf '#!/bin/sh\n[ "$1" = -V ] && { echo "cargo %s (%s)"; exit 0; }\nexec "%s" "$@"\n' "${version%%-*}" "$version" "$real" > "$1/cargo"
chmod +x "$1/cargo" && echo "$1"
