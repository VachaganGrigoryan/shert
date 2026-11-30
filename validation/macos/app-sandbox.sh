#!/bin/sh
set -eu

if [ "$#" -gt 1 ] || [ "$(uname -sm)" != 'Darwin arm64' ] || [ "$(id -u)" -eq 0 ]; then
    echo "usage on Apple Silicon macOS as a regular user: sh $0 [SPACE_NODE]" >&2
    exit 2
fi

source_dir=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd -P)
node=${1-}
identity=${SHERT_M52_SIGNING_IDENTITY:--}
work=$(mktemp -d /private/tmp/shert-app-sandbox.XXXXXXXX) || exit 2
sentinel=
cleaned=0
cleanup() {
    status=$?
    trap - EXIT
    rm -rf -- "$work" || status=2
    if [ -n "$sentinel" ]; then
        rm -f -- "$sentinel" || status=2
    fi
    if [ "$cleaned" -eq 0 ] && [ "$status" -ne 0 ]; then
        status=2
    fi
    printf 'App Sandbox access gate exit=%s (0 passed, 1 unmet requirement, 2 incomplete)\n' "$status"
    exit "$status"
}
trap cleanup EXIT
trap 'exit 2' HUP INT TERM
umask 077

bundle_id="org.shert.validation.sandbox.${work##*.}"
for instance in a b; do
    container="$HOME/Library/Containers/$bundle_id.$instance"
    if [ -e "$container" ] || [ -L "$container" ]; then
        echo "INCOMPLETE App Sandbox fixture would reuse an existing container" >&2
        exit 2
    fi
done

cat > "$work/entitlements.plist" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>com.apple.security.app-sandbox</key><true/>
</dict></plist>
PLIST
cat > "$work/inherit.plist" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>com.apple.security.app-sandbox</key><true/>
<key>com.apple.security.inherit</key><true/>
</dict></plist>
PLIST

sw_vers
uname -smr
xcrun --sdk macosx --show-sdk-version
xcrun --sdk macosx clang -std=c11 -Wall -Wextra -Werror -framework Foundation \
    -o "$work/control" "$source_dir/app-sandbox.m"
codesign --verify --strict "$work/control"
shasum -a 256 "$work/control"
if [ -n "$node" ]; then
    case "$node" in
        /*) ;;
        *) node="$PWD/$node" ;;
    esac
    codesign --verify --strict "$node"
    "$work/control" node-version "$node"
    codesign -dv "$node" 2>&1
    shasum -a 256 "$node"
else
    echo 'INCOMPLETE Space Node v22.23.5 executable was not supplied'
fi

for instance in a b; do
    app="$work/$instance.app"
    mkdir -p "$app/Contents/MacOS"
    cat > "$app/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleIdentifier</key><string>$bundle_id.$instance</string>
<key>CFBundleExecutable</key><string>probe</string>
<key>CFBundlePackageType</key><string>APPL</string>
</dict></plist>
PLIST
    cp "$work/control" "$app/Contents/MacOS/probe"
    cp "$work/control" "$app/Contents/MacOS/embedded"
    if [ "$identity" = - ]; then
        set --
    else
        set -- --options runtime
    fi
    codesign --force --sign "$identity" "$@" --entitlements "$work/inherit.plist" "$app/Contents/MacOS/embedded"
    codesign --force --sign "$identity" "$@" --entitlements "$work/entitlements.plist" "$app"
    codesign --verify --strict --deep "$app"
    signature=$(codesign -d --verbose=2 "$app" 2>&1)
    printf '%s\n' "$signature"
    if [ "$identity" != - ] && ! printf '%s\n' "$signature" | /usr/bin/grep -q '^Authority=Developer ID Application:'; then
        echo 'INCOMPLETE signing test requires a Developer ID Application identity' >&2
        exit 2
    fi
    shasum -a 256 "$app/Contents/MacOS/probe" "$app/Contents/MacOS/embedded"
done

sentinel=$(mktemp "$HOME/.shert-app-sandbox-sentinel.XXXXXXXX")
printf '%s\n' 'Shert App Sandbox fixture' > "$sentinel"
echo "Disposable identities: $bundle_id.a and $bundle_id.b"
if [ "$identity" = - ]; then
    echo 'Signing arm: ad hoc. The Developer ID arm requires SHERT_M52_SIGNING_IDENTITY.'
fi
status=0
"$work/control" driver "$work" "$HOME/Library/Containers/$bundle_id" "$sentinel" "$node" || status=$?
echo "macOS may retain app container bookkeeping for $bundle_id.a and $bundle_id.b"
case "$status" in
    0) if [ -z "$node" ]; then status=2; fi ;;
    1|2) ;;
    *) status=2 ;;
esac
cleaned=1
exit "$status"
