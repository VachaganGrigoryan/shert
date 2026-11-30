#!/bin/sh
set -eu

if [ "$(uname -sm)" != 'Darwin arm64' ] || [ "$(id -u)" -eq 0 ]; then
    echo 'INCOMPLETE ownership probe requires Apple Silicon macOS as a regular user' >&2
    exit 2
fi
if [ "$#" -ne 0 ]; then
    echo 'Usage: sh validation/macos/launchd-ownership.sh' >&2
    exit 2
fi

umask 077
source_dir=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd -P)
work=$(mktemp -d /private/tmp/shert-m52-owner.XXXXXXXX) || exit 2
label="org.shert.validation.ownership.${work##*.}"
domain="gui/$(id -u)"
job="$domain/$label"
registered=false
bootstrap_attempted=false
control=
outcome=2
cleanup() {
    trap - EXIT HUP INT TERM
    if [ "$bootstrap_attempted" = true ] && [ "$registered" = false ] &&
        launchctl print "$job" >/dev/null 2>&1; then
        registered=true
    fi
    if [ "$registered" = true ]; then
        if ! launchctl bootout "$job"; then
            echo "INCOMPLETE could not remove $job, retaining fixtures at $work" >&2
            outcome=2
        else
            registered=false
        fi
    fi
    if [ -n "$control" ]; then
        kill "$control" 2>/dev/null || :
        wait "$control" 2>/dev/null || :
    fi
    if [ "$registered" = false ]; then
        rm -rf -- "$work" || outcome=2
    fi
    case "$outcome" in
        0) echo 'Launchd ownership exit=0 (all prototype checks passed)' ;;
        1) echo 'Launchd ownership exit=1 (observed failure)' ;;
        2) echo 'Launchd ownership exit=2 (incomplete)' ;;
    esac
    exit "$outcome"
}
trap cleanup EXIT
trap 'exit 2' HUP INT TERM

failed_gate() {
    echo "FAIL $1"
    outcome=1
    exit 1
}

sw_vers
uname -smr
xcrun --sdk macosx --show-sdk-version
app="$work/Owner.app"
leader="$app/Contents/MacOS/owner"
helper="$app/Contents/MacOS/child"
fixture="$work/fixture"
mkdir -p "$app/Contents/MacOS"
cat > "$app/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleIdentifier</key><string>$label</string>
<key>CFBundleExecutable</key><string>owner</string>
<key>CFBundlePackageType</key><string>APPL</string>
</dict></plist>
PLIST
cat > "$work/sandbox.plist" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
<key>com.apple.security.app-sandbox</key><true/>
</dict></plist>
PLIST
cat > "$work/inherit.plist" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
<key>com.apple.security.app-sandbox</key><true/>
<key>com.apple.security.inherit</key><true/>
</dict></plist>
PLIST
xcrun --sdk macosx clang -std=c11 -Wall -Wextra -Werror \
    -o "$fixture" "$source_dir/launchd-ownership.c" || exit 2
cp "$fixture" "$leader" || exit 2
cp "$fixture" "$helper" || exit 2
identity=${SHERT_M52_SIGNING_IDENTITY:--}
if [ "$identity" != - ]; then
    set -- --options runtime
fi
codesign --force --sign "$identity" "$@" --entitlements "$work/inherit.plist" "$helper" || exit 2
codesign --force --sign "$identity" "$@" --entitlements "$work/sandbox.plist" "$app" || exit 2
codesign --verify --strict --deep "$app" || exit 2
codesign --display --verbose=2 --entitlements - "$leader" 2>&1 || exit 2
shasum -a 256 "$leader" "$helper" || exit 2

out="$work/job.log"
err="$work/job.err"
sentinel="$work/host-sentinel"
printf '%s\n' 'Shert ownership probe' > "$sentinel" || exit 2
test "$(cat "$sentinel")" = 'Shert ownership probe' || exit 2
touch "$out" "$err" || exit 2
cat > "$work/job.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
<key>Label</key><string>$label</string>
<key>ProgramArguments</key><array><string>$leader</string><string>$helper</string><string>$sentinel</string></array>
<key>AbandonProcessGroup</key><false/>
<key>RunAtLoad</key><true/>
<key>StandardOutPath</key><string>$out</string>
<key>StandardErrorPath</key><string>$err</string>
</dict></plist>
PLIST
plutil -lint "$work/job.plist" || exit 2
if launchctl print "$job" >/dev/null 2>&1; then
    echo 'INCOMPLETE fixture label already exists' >&2
    exit 2
fi
echo "launchctl bootstrap $domain $work/job.plist"
bootstrap_attempted=true
launchctl bootstrap "$domain" "$work/job.plist" || exit 2
registered=true
sleep 20 &
control=$!

ready=
for attempt in $(seq 1 40); do
    ready=$(awk '/^READY / && NF == 3 { print $2, $3; exit }' "$out")
    [ -z "$ready" ] || break
    sleep 0.1
done
cat "$out" "$err"
if [ -z "$ready" ]; then
    echo 'INCOMPLETE launchd job never reached readiness' >&2
    launchctl print "$job" || :
    exit 2
fi
read -r owner child <<EOF
$ready
EOF
case "$owner $child" in
    *[!0-9\ ]*|0\ *|*\ 0|1\ *|*\ 1) exit 2 ;;
esac

group_members() {
    ps -axo pid=,pgid=,stat= > "$work/processes" || return 2
    awk -v group="$owner" '$2 == group { print $1, $2, $3 }' "$work/processes"
}

before=$(group_members) || exit 2
printf 'process group before guardian death\n%s\n' "$before"
if ! printf '%s\n' "$before" | awk -v owner="$owner" -v child="$child" '
    $1 == owner && $3 !~ /^Z/ { leader = 1 }
    $1 == child && $3 !~ /^Z/ { worker = 1 }
    END { exit !(leader && worker) }
'; then
    echo 'INCOMPLETE expected guardian and worker were not live in the job process group' >&2
    exit 2
fi
echo "launchctl kill SIGKILL $job"
start=$("$fixture" clock) || exit 2
launchctl kill SIGKILL "$job" || exit 2
while :; do
    after=$(group_members) || exit 2
    now=$("$fixture" clock) || exit 2
    elapsed=$((now - start))
    [ -n "$after" ] && [ "$elapsed" -lt 8000 ] || break
    sleep 0.1
done
printf 'process group %s ms after kill request\n%s\n' "$elapsed" "${after:-(empty)}"
if ! kill -0 "$control" 2>/dev/null; then
    failed_gate 'unrelated control process did not survive'
fi
if [ -n "$after" ] || [ "$elapsed" -gt 8000 ]; then
    failed_gate 'launchd did not drain the job process group within eight seconds'
fi
echo 'PASS launchd drained the same process group and unrelated control survived'
read -r membership <<EOF
$(awk '/^MEMBERSHIP / { print; exit }' "$out")
EOF
case "$membership" in
    *setsid=1*|*setpgid=1*|*spawn=1*|*spawn_control=1*)
        failed_gate 'App Sandbox allowed a child to leave the launchd process group' ;;
    'MEMBERSHIP setsid=0 setpgid=0 spawn=0 spawn_control=0') outcome=0; exit 0 ;;
    *) echo 'INCOMPLETE process-group membership checks'; exit 2 ;;
esac
