#!/bin/zsh
# A release of Layr.app (the LayrFS app) for other Macs: Developer ID signature, notarization, stapled
# ticket, and a zip (Layr-<version>.zip in build-release/).
#
# Needs a paid Apple Developer team, signed in to Xcode (Settings > Accounts) with the role
# Account Holder or Admin. Xcode then signs with a cloud-managed Developer ID certificate and
# makes the profiles (-allowProvisioningUpdates); the App IDs dev.layr.fshost and
# dev.layr.fshost.fs need the FSKit capability (com.apple.developer.fskit.fsmodule).
# Notarization: by default Xcode uploads the app with the signed-in account. With
# NOTARY_PROFILE (xcrun notarytool store-credentials <name> ...), notarytool does it instead.
#
# Usage: TEAM_ID=<team> [NOTARY_PROFILE=<name>] [VERSION=<x.y>] ./release.sh
set -euo pipefail
D=${0:A:h}
cd $D
: ${TEAM_ID:?set TEAM_ID to the Apple Developer team}
NOTARY_PROFILE=${NOTARY_PROFILE:-}
SKIP_APP_NOTARIZE=${SKIP_APP_NOTARIZE:-}
VERSION=${VERSION:-$(awk '/MARKETING_VERSION/ { gsub(/"/, "", $2); print $2; exit }' project.yml)}
OUT=$D/build-release
XCODE_DERIVED_DIR=${XCODE_DERIVED_DIR:-$HOME/Library/Caches/layr-release/xcode-derived}
LSREGISTER=/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister
unregister_build_apps() {
    # Unregister temporary build/archive/export copies so LaunchServices never shadows the
    # installed Layr.app with a higher-version build artifact and breaks LayrFS mounts.
    local app
    for app in \
        "$OUT/xcode/Build/Intermediates.noindex/ArchiveIntermediates/LayrFSHost/InstallationBuildProductsLocation/Applications/Layr.app" \
        "$OUT/xcode/Build/Products/Release/Layr.app" \
        "$OUT/LayrFSHost.xcarchive/Products/Applications/Layr.app" \
        "$OUT/export/Layr.app"; do
        [ -d "$app/Contents/Extensions/LayrFS.appex" ] && "$LSREGISTER" -u "$app/Contents/Extensions/LayrFS.appex" >/dev/null 2>&1 || true
        [ -d "$app" ] && "$LSREGISTER" -u "$app" >/dev/null 2>&1 || true
    done
}
trap unregister_build_apps EXIT
rm -rf $OUT
mkdir -p $OUT "$XCODE_DERIVED_DIR"

DESTINATION=export
if [ -z "$SKIP_APP_NOTARIZE" ] && [ -z "$NOTARY_PROFILE" ]; then
    DESTINATION=upload
fi

REPO_DIR="$D/../.."
TARGET_DIR="${CARGO_TARGET_DIR:-$REPO_DIR/target}"
LAYR_VFS2_LIB_DIR="${LAYR_VFS2_LIB_DIR:-$TARGET_DIR/release}"
if [ ! -f "$LAYR_VFS2_LIB_DIR/liblayr_vfs_fskit.a" ]; then
    (cd "$REPO_DIR" && CARGO_TARGET_DIR="$TARGET_DIR" cargo rustc --release --locked -p layr-vfs-fskit --crate-type staticlib)
fi

# Content-addressed cache of signed Layr.app: keyed by TEAM_ID, rust-toolchain.toml, and all
# LayrFS / FSKit / VFS source trees (excluding release.sh & build artifacts). Reusing the
# verified Developer-ID-signed Layr.app when FSKit sources are unchanged cuts ~25 s to < 0.5 s.
APP_CACHE_ROOT="${LAYR_APP_CACHE_DIR:-$HOME/Library/Caches/layr-release/layr-app-cache}"
APP_CACHE_KEY=$(python3 - "$D" "$REPO_DIR" "$TEAM_ID" <<'PY'
import hashlib, os, re, sys
layrfs_dir, repo_dir, team = sys.argv[1:4]
h = hashlib.sha256()
h.update(f"team:{team}\n".encode())

def hash_tree(root, label, skip_files=()):
    for dirpath, dirnames, filenames in os.walk(root):
        dirnames[:] = sorted(d for d in dirnames if not d.startswith("build") and not d.endswith(".xcodeproj") and d not in (".git", "target"))
        for name in sorted(filenames):
            if name == ".DS_Store" or name in skip_files:
                continue
            full = os.path.join(dirpath, name)
            rel = os.path.relpath(full, root)
            h.update(f"{label}:{rel}\n".encode())
            with open(full, "rb") as f:
                for chunk in iter(lambda: f.read(1 << 20), b""):
                    h.update(chunk)

hash_tree(layrfs_dir, "layrfs", skip_files=("release.sh",))
for crate in ("layr-vfs-fskit", "layr-vfs-core", "layr-objects"):
    hash_tree(os.path.join(repo_dir, "crates", crate), crate)
toolchain = os.path.join(repo_dir, "rust-toolchain.toml")
if os.path.isfile(toolchain):
    h.update(b"rust-toolchain.toml\n")
    h.update(open(toolchain, "rb").read())
cargo_toml = os.path.join(repo_dir, "Cargo.toml")
if os.path.isfile(cargo_toml):
    # Ignore workspace patch version bumps so CLI-only releases hit the signed Layr.app cache.
    txt = re.sub(r'^version = "[^"]+"$', 'version = "<masked>"', open(cargo_toml).read(), flags=re.M)
    h.update(b"Cargo.toml\n")
    h.update(txt.encode())
print(h.hexdigest()[:32])
PY
)
CACHED_APP="$APP_CACHE_ROOT/$APP_CACHE_KEY/Layr.app"
if [ -n "$SKIP_APP_NOTARIZE" ] && [ -d "$CACHED_APP" ] && codesign --verify --deep --strict "$CACHED_APP" >/dev/null 2>&1; then
    mkdir -p "$OUT/export"
    ditto "$CACHED_APP" "$OUT/export/Layr.app"
    APP="$OUT/export/Layr.app"
    echo "done: $APP (cached $APP_CACHE_KEY)"
    exit 0
fi

command -v xcodegen >/dev/null && xcodegen generate >/dev/null
echo "archive"
xcodebuild -project LayrFSHost.xcodeproj -scheme LayrFSHost -configuration Release \
    -derivedDataPath "$XCODE_DERIVED_DIR" \
    -archivePath $OUT/LayrFSHost.xcarchive DEVELOPMENT_TEAM=$TEAM_ID MARKETING_VERSION=$VERSION \
    CURRENT_PROJECT_VERSION=$VERSION \
    LAYR_VFS2_LIB_DIR="$LAYR_VFS2_LIB_DIR" \
    -allowProvisioningUpdates archive > $OUT/archive.log 2>&1 ||
    { grep -E "error:" $OUT/archive.log | sort -u >&2; exit 1; }

cat > $OUT/export.plist <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>method</key><string>developer-id</string>
    <key>teamID</key><string>$TEAM_ID</string>
    <key>signingStyle</key><string>automatic</string>
    <key>destination</key><string>$DESTINATION</string>
</dict>
</plist>
EOF
echo "export (Developer ID, $DESTINATION)"
xcodebuild -exportArchive -archivePath $OUT/LayrFSHost.xcarchive -exportOptionsPlist $OUT/export.plist \
    -exportPath $OUT/export -allowProvisioningUpdates > $OUT/export.log 2>&1 ||
    { grep -E "error:" $OUT/export.log | sort -u >&2; exit 1; }
APP=$OUT/export/Layr.app
ZIP=$OUT/Layr-$VERSION.zip

if [ -n "$SKIP_APP_NOTARIZE" ]; then
    echo "skip app notarization (notarized inside parent .pkg)"
elif [ "$DESTINATION" = upload ]; then
    # Xcode uploaded the archive for notarization: wait for the ticket, then take the app.
    echo "notarize (Xcode account)"
    for _ in $(seq 1 120); do
        xcodebuild -exportNotarizedApp -archivePath $OUT/LayrFSHost.xcarchive -exportPath $OUT/export \
            > $OUT/notarized.log 2>&1 && break
        sleep 15
    done
    [ -d $APP ] || { tail -20 $OUT/notarized.log >&2; exit 1; }
else
    echo "notarize (notarytool)"
    ditto -c -k --keepParent $APP $OUT/notarize.zip
    xcrun notarytool submit $OUT/notarize.zip --keychain-profile $NOTARY_PROFILE --wait > $OUT/notarize.log 2>&1 ||
        { cat $OUT/notarize.log >&2; exit 1; }
    grep -q "status: Accepted" $OUT/notarize.log || { cat $OUT/notarize.log >&2; exit 1; }
    rm $OUT/notarize.zip
    xcrun stapler staple $APP
fi

codesign --verify --deep --strict $APP
# The output first, then the test: with pipefail, grep -q ends the pipe early and codesign fails on the closed
# pipe, so a signed app counted as unsigned (2026-11-22).
signature=$(codesign -dvv $APP 2>&1)
[[ "$signature" == *"Authority=Developer ID Application"* ]] ||
    { echo "the app is not signed with Developer ID" >&2; exit 1; }
entitlements=$(codesign -d --entitlements - $APP/Contents/Extensions/LayrFS.appex 2>/dev/null) || true
[[ "$entitlements" == *com.apple.developer.fskit.fsmodule* ]] ||
    { echo "the extension lacks the FSKit entitlement" >&2; exit 1; }
if [ -z "$SKIP_APP_NOTARIZE" ]; then
    xcrun stapler validate $APP
    spctl --assess --type execute --verbose $APP
    ditto -c -k --keepParent $APP $ZIP
    shasum -a 256 $ZIP | tee $ZIP.sha256
    echo "done: $ZIP"
else
    # Populate the content-addressed signed Layr.app cache atomically (keep newest 3 entries).
    mkdir -p "$APP_CACHE_ROOT"
    cache_tmp="$APP_CACHE_ROOT/.tmp-$APP_CACHE_KEY-$$"
    rm -rf "$cache_tmp"
    mkdir -p "$cache_tmp"
    ditto "$APP" "$cache_tmp/Layr.app"
    rm -rf "$APP_CACHE_ROOT/$APP_CACHE_KEY"
    mv "$cache_tmp" "$APP_CACHE_ROOT/$APP_CACHE_KEY"
    ls -1dt "$APP_CACHE_ROOT"/*/ 2>/dev/null | tail -n +4 | while IFS= read -r old; do [ -n "$old" ] && rm -rf "$old"; done || true
    echo "done: $APP"
fi
