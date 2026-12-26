#!/bin/zsh
# The macOS installer of layr: layr-<version>.pkg in packaging/macos/build/. It installs
#   /usr/local/bin/layr          the command (Developer ID signature, hardened runtime)
#   /usr/local/bin/layr-cc       symlink to layr (stateless compiler cache multicall)
#   /Applications/Layr.app       the LayrFS file system extension of fast lines
# and brings an older layr in ~/.local/bin (install.sh) to this version (user-layr.sh). It restarts
# the daemon job of the person at the screen on the new layr.
# and then opens the app as the person who installs it: the system registers the extension, and
# the app opens the settings pane where that person turns LayrFS on (only a person can).
# macOS 27 or later, Apple silicon.
#
# Needs, in the login keychain of this Mac (Xcode > Settings > Accounts > Manage Certificates,
# role Account Holder or Admin):
#   Developer ID Application: <name> (<team>)   signs layr
#   Developer ID Installer: <name> (<team>)     signs the package
# and notarytool credentials (once): xcrun notarytool store-credentials <profile> --apple-id <id>
#   --team-id <team> (an app-specific password from account.apple.com).
#
# Usage: TEAM_ID=<team> NOTARY_PROFILE=<profile> ./build-pkg.sh
#   UNSIGNED=1 ./build-pkg.sh   a package without signatures or notarization (a test of the layout)
#   LAYR_BIN=<path>              package this release build of layr (its version must be the one of
#                                Cargo.toml) instead of a cargo build in target/
set -euo pipefail
D=${0:A:h}
REPO=${D:h:h}
OUT=$D/build
LSREGISTER=/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister
unregister_build_apps() {
    # Unregister staging/build copies so LaunchServices keeps pointing at the installed Layr.app.
    local app
    for app in \
        "$OUT/xcode/Build/Products/Release/Layr.app" \
        "$OUT/root/Applications/Layr.app" \
        "$REPO/tools/layrfs/build-release/export/Layr.app"; do
        [ -d "$app/Contents/Extensions/LayrFS.appex" ] && "$LSREGISTER" -u "$app/Contents/Extensions/LayrFS.appex" >/dev/null 2>&1 || true
        [ -d "$app" ] && "$LSREGISTER" -u "$app" >/dev/null 2>&1 || true
    done
}
trap unregister_build_apps EXIT
UNSIGNED=${UNSIGNED:-}
LAYR_BIN=${LAYR_BIN:-}
VERSION=$(awk -F'"' '/^version *=/ { print $2; exit }' $REPO/Cargo.toml)
PKG=$OUT/layr-$VERSION.pkg
[ "$(uname -m)" = arm64 ] || { echo "build on Apple silicon" >&2; exit 1; }

if [ -z "$UNSIGNED" ]; then
    : ${TEAM_ID:?set TEAM_ID to the Apple Developer team}
    : ${NOTARY_PROFILE:?set NOTARY_PROFILE (see the header of this script)}
    identity() { # identity <kind>: the first valid identity of that kind for the team
        local args=(-v)
        [ -n "${2:-}" ] && args+=(-p "$2")
        security find-identity "${args[@]}" | awk -v k="$1" -v t="($TEAM_ID)" \
            'index($0, k) && index($0, t) { sub(/^[^"]*"/, ""); sub(/"$/, ""); print; exit }'
    }
    APP_ID=$(identity "Developer ID Application:" codesigning)
    INSTALLER_ID=$(identity "Developer ID Installer:")
    [ -n "$APP_ID" ] || { echo "no Developer ID Application certificate of team $TEAM_ID (see the header)" >&2; exit 1; }
    [ -n "$INSTALLER_ID" ] || { echo "no Developer ID Installer certificate of team $TEAM_ID (see the header)" >&2; exit 1; }
fi
rm -rf $OUT
mkdir -p $OUT/root/usr/local/bin $OUT/root/Applications $OUT/scripts

echo "layr $VERSION"
if [ -z "$LAYR_BIN" ]; then
    (cd $REPO && cargo build --release --locked -q -p layr-cli)
    LAYR_BIN=$REPO/target/release/layr
fi
[[ "$("$LAYR_BIN" version)" == "layr version $VERSION "* ]] ||
    { echo "$LAYR_BIN is not layr $VERSION" >&2; exit 1; }
cp "$LAYR_BIN" $OUT/root/usr/local/bin/layr
strip -S $OUT/root/usr/local/bin/layr
if [ -z "$UNSIGNED" ]; then
    codesign --force --options runtime --timestamp --identifier layr --sign "$APP_ID" $OUT/root/usr/local/bin/layr
fi
ln -s layr $OUT/root/usr/local/bin/layr-cc

echo "Layr.app"
if [ -z "$UNSIGNED" ]; then
    # Developer ID signature of Layr.app; Apple's notarytool notarizes Layr.app + LayrFS.appex
    # recursively inside the final .pkg below (avoiding two serial Apple notary waits!).
    TEAM_ID=$TEAM_ID NOTARY_PROFILE=$NOTARY_PROFILE SKIP_APP_NOTARIZE=1 VERSION=$VERSION \
        LAYR_VFS2_LIB_DIR="${LAYR_VFS2_LIB_DIR:-}" $REPO/tools/layrfs/release.sh >/dev/null
    ditto $REPO/tools/layrfs/build-release/export/Layr.app $OUT/root/Applications/Layr.app
else
    (cd $REPO/tools/layrfs && { command -v xcodegen >/dev/null && xcodegen generate >/dev/null || true; } &&
        xcodebuild -project LayrFSHost.xcodeproj -scheme LayrFSHost -configuration Release \
            -derivedDataPath $OUT/xcode CODE_SIGNING_ALLOWED=NO \
            MARKETING_VERSION=$VERSION CURRENT_PROJECT_VERSION=$VERSION build > $OUT/xcode.log 2>&1) ||
        { grep -E "error:" $OUT/xcode.log | sort -u >&2; exit 1; }
    ditto $OUT/xcode/Build/Products/Release/Layr.app $OUT/root/Applications/Layr.app
fi

cat > $OUT/scripts/postinstall <<'EOF'
#!/bin/sh
# Open the app as the person at the screen: the system registers the extension, and the app
# opens the settings pane when LayrFS is off. No one at the screen: the first open does it.
# Another target volume ($3) is not this system: its first start registers the app.
[ "${3:-/}" = / ] || exit 0
lsregister=/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister
# Packages up to 0.53 installed the same app as LayrFSHost.app: two copies carry one extension.
old=/Applications/LayrFSHost.app
if [ "$(/usr/bin/defaults read "$old/Contents/Info" CFBundleIdentifier 2>/dev/null)" = dev.layr.fshost ]; then
    $lsregister -u "$old" 2>/dev/null || true
    rm -rf "$old"
fi
$lsregister -f /Applications/Layr.app
user=$(stat -f %Su /dev/console)
[ -n "$user" ] && [ "$user" != root ] || exit 0
uid=$(id -u "$user")
# layr of install.sh in ~/.local/bin comes first for the app, the daemon job and the shell: bring an
# older one to this version (user-layr.sh), then restart the daemon on the new layr.
home=$(/usr/bin/dscl . -read "/Users/$user" NFSHomeDirectory 2>/dev/null | awk '{ print $2 }')
[ -z "$home" ] || /bin/sh "$(dirname "$0")/user-layr.sh" "$user" "$home" /usr/local/bin/layr || true
if info=$(launchctl print "gui/$uid/ws.layr.daemon" 2>/dev/null); then
    plist="$home/Library/LaunchAgents/ws.layr.daemon.plist"
    needs_lwcr_reload() {
        case "$1" in
            *"needs LWCR update"*) return 0 ;;
            *"job state = spawn failed"*)
                case "$1" in *"last exit code = 78"*) return 0 ;; esac
                ;;
        esac
        return 1
    }
    daemon_running=0
    case "$info" in
        *"	state = running"*|*"	job state = running"*) daemon_running=1 ;;
    esac
    safe_to_restart=1
    if [ "$daemon_running" -eq 1 ]; then
        daemon_pid=$(printf '%s\n' "$info" | awk '$1 == "pid" && $2 == "=" { print $3; exit }')
        daemon_home=$(/usr/libexec/PlistBuddy -c "Print :ProgramArguments" "$plist" 2>/dev/null | awk '
            next_arg { gsub(/^[[:space:]]+|[[:space:]]+$/, ""); if ($0 != "") { print; exit }; next_arg=0; next }
            { line=$0; gsub(/^[[:space:]]+|[[:space:]]+$/, "", line) }
            line == "--home" { next_arg=1; next }
            index(line, "--home=") == 1 { val=substr(line, 8); if (val != "") { print val; exit } }
        ' || true)
        [ -n "$daemon_home" ] || daemon_home=$(/usr/libexec/PlistBuddy -c "Print :EnvironmentVariables:LAYR_HOME" "$plist" 2>/dev/null || true)
        [ -n "$daemon_home" ] || daemon_home="$home/.layr"
        safe_to_restart=0
        status_tmp=$(mktemp /tmp/layr-host-status.XXXXXX 2>/dev/null || true)
        if [ -n "$status_tmp" ]; then
            if launchctl asuser "$uid" sudo -u "$user" /usr/local/bin/layr --home "$daemon_home" host status --json >"$status_tmp" 2>/dev/null; then
                safe_to_restart=$(/usr/bin/osascript -l JavaScript -e '
                    ObjC.import("Foundation");
                    function run(argv) {
                        if (!/^[1-9][0-9]*$/.test(argv[0] || "")) return "0";
                        var pid = Number(argv[0]);
                        var data = $.NSData.dataWithContentsOfFile(argv[1]);
                        if (!data || data.length === 0) return "0";
                        var ns = $.NSString.alloc.initWithDataEncoding(data, $.NSUTF8StringEncoding);
                        if (!ns || ns.isNil()) return "0";
                        var text = ObjC.unwrap(ns);
                        if (text.indexOf("\0") !== -1) return "0";
                        var d = JSON.parse(text);
                        if (!d || typeof d !== "object") return "0";
                        if (!d.state || d.state.pid !== pid || d.state.predecessor != null) return "0";
                        if (!d.live || d.live.pid !== pid || !Array.isArray(d.live.mounted_lines) || d.live.mounted_lines.length !== 0) return "0";
                        return "1";
                    }
                ' "$daemon_pid" "$status_tmp" 2>/dev/null || echo 0)
            fi
            rm -f "$status_tmp"
        fi
        [ "$safe_to_restart" = "1" ] || safe_to_restart=0
        if [ "$safe_to_restart" -eq 0 ]; then
            echo "layr: ws.layr.daemon (pid ${daemon_pid:-unknown}) has active mounts or uncertain state; skipping restart" >&2
        fi
    fi
    if [ "$safe_to_restart" -eq 1 ]; then
        needs_reload=0
        if needs_lwcr_reload "$info"; then
            needs_reload=1
        elif ! launchctl kickstart -kp "gui/$uid/ws.layr.daemon" >/dev/null 2>&1; then
            needs_reload=1
        else
            post=$(launchctl print "gui/$uid/ws.layr.daemon" 2>/dev/null || true)
            needs_lwcr_reload "$post" && needs_reload=1
        fi
        if [ "$needs_reload" -eq 1 ]; then
            reloaded=0
            if [ -n "$home" ] && [ -f "$plist" ]; then
                launchctl bootout "gui/$uid/ws.layr.daemon" >/dev/null 2>&1 || true
                for _ in 1 2 3 4 5; do
                    sleep 1
                    if launchctl bootstrap "gui/$uid" "$plist" >/dev/null 2>&1; then
                        sleep 1
                        post=$(launchctl print "gui/$uid/ws.layr.daemon" 2>/dev/null || true)
                        if [ -n "$post" ] && ! needs_lwcr_reload "$post"; then
                            reloaded=1
                        fi
                        break
                    fi
                done
            fi
            if [ "$reloaded" -eq 0 ]; then
                echo "layr: failed to reload ws.layr.daemon; run: launchctl bootout gui/$uid/ws.layr.daemon && launchctl bootstrap gui/$uid '$plist'" >&2
            fi
        fi
    fi
fi
launchctl asuser "$uid" sudo -u "$user" /usr/bin/open -g /Applications/Layr.app || true
exit 0
EOF
chmod 755 $OUT/scripts/postinstall
install -m 755 $D/user-layr.sh $OUT/scripts/user-layr.sh

# No quarantine or other attributes in the payload (the system keeps com.apple.provenance; the
# installer sets it back as an attribute).
xattr -cr $OUT/root
# The app stays in /Applications: without this the installer moves an older copy that it finds
# elsewhere (BundleIsRelocatable), and a moved app turns the extension off.
pkgbuild --analyze --root $OUT/root $OUT/components.plist >/dev/null
plutil -replace 0.BundleIsRelocatable -bool NO $OUT/components.plist
pkgbuild --root $OUT/root --component-plist $OUT/components.plist --scripts $OUT/scripts \
    --identifier dev.layr.pkg --version $VERSION --install-location / $OUT/layr-component.pkg >/dev/null

cat > $OUT/distribution.xml <<EOF
<?xml version="1.0" encoding="utf-8"?>
<installer-gui-script minSpecVersion="2">
    <title>layr $VERSION</title>
    <options customize="never" require-scripts="true" hostArchitectures="arm64"/>
    <domains enable_localSystem="true"/>
    <allowed-os-versions><os-version min="27.0"/></allowed-os-versions>
    <choices-outline><line choice="default"><line choice="dev.layr.pkg"/></line></choices-outline>
    <choice id="default"/>
    <choice id="dev.layr.pkg" visible="false"><pkg-ref id="dev.layr.pkg"/></choice>
    <pkg-ref id="dev.layr.pkg" version="$VERSION" onConclusion="none">layr-component.pkg</pkg-ref>
</installer-gui-script>
EOF
if [ -n "$UNSIGNED" ]; then
    productbuild --distribution $OUT/distribution.xml --package-path $OUT $PKG >/dev/null
else
    productbuild --distribution $OUT/distribution.xml --package-path $OUT --sign "$INSTALLER_ID" --timestamp $PKG >/dev/null
    echo "notarize"
    xcrun notarytool submit $PKG --keychain-profile $NOTARY_PROFILE --wait > $OUT/notarize.log 2>&1 ||
        { cat $OUT/notarize.log >&2; exit 1; }
    grep -q "status: Accepted" $OUT/notarize.log || { cat $OUT/notarize.log >&2; exit 1; }
    xcrun stapler staple $PKG >/dev/null
    xcrun stapler validate $PKG >/dev/null
    spctl --assess --type install --verbose $PKG
fi
shasum -a 256 $PKG | tee $PKG.sha256
echo "done: $PKG"
