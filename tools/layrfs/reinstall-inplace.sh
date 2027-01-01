#!/bin/zsh
# Rebuild signed dual v1+v2 Layr.app and copy over the installed app without unregistering it.
# The copy keeps the path that the system registered: a moved app turns LayrFS off.
set -euo pipefail
cd ${0:A:h}
TEAM_ID=${TEAM_ID:-5Q4QCM2MA2}
if [ -z "${DEVELOPER_DIR:-}" ] && [ -d /Applications/Xcode.app/Contents/Developer ]; then
    export DEVELOPER_DIR=/Applications/Xcode.app/Contents/Developer
fi
REPO_DIR="$PWD/../.."
TARGET_DIR="${CARGO_TARGET_DIR:-$REPO_DIR/target}"
DERIVED_DIR="${DERIVED_DIR:-$PWD/build-signed}"
LSREGISTER=/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister

echo "building liblayr_vfs_fskit.a (release)..."
(cd "$REPO_DIR" && CARGO_TARGET_DIR="$TARGET_DIR" cargo rustc --release -p layr-vfs-fskit --crate-type staticlib)
command -v xcodegen >/dev/null && xcodegen generate >/dev/null

echo "building signed Layr.app (team $TEAM_ID)..."
xcodebuild -project LayrFSHost.xcodeproj -scheme LayrFSHost -configuration Release \
    -derivedDataPath "$DERIVED_DIR" \
    DEVELOPMENT_TEAM="$TEAM_ID" \
    LAYR_VFS2_LIB_DIR="$TARGET_DIR/release" \
    -allowProvisioningUpdates -allowProvisioningDeviceRegistration build > "$DERIVED_DIR.log" 2>&1 ||
    { grep -E "error:" "$DERIVED_DIR.log" | sort -u >&2; exit 1; }

BUILT_APP="$DERIVED_DIR/Build/Products/Release/Layr.app"
codesign --verify --deep --strict "$BUILT_APP"
appex=$(pluginkit -m -v -i dev.layr.fshost.fs | awk -F'\t' 'NF { print $NF; exit }' | sed 's/^ *//')
dest=${appex:+${appex:h:h:h}}
dest=${dest:-~/Applications/Layr.app}

pkill -x LayrFS 2>/dev/null || true
sleep 1
ditto "$BUILT_APP" "$dest"
"$LSREGISTER" -u "$BUILT_APP/Contents/Extensions/LayrFS.appex" >/dev/null 2>&1 || true
"$LSREGISTER" -u "$BUILT_APP" >/dev/null 2>&1 || true
sleep 2
echo "installed: $dest"
pluginkit -m -A -D -v -i dev.layr.fshost.fs
