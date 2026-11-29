#!/bin/sh
set -eu

if [ "$(uname -sm)" != "Darwin arm64" ] || [ "$(id -u)" -eq 0 ]; then
    echo "M5 containment gate requires native Apple Silicon macOS as a regular user" >&2
    exit 1
fi

source_dir=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd -P)
work=$(mktemp -d /private/tmp/shert-m5.XXXXXXXX)
trap 'rm -rf -- "$work"' EXIT
trap 'exit 1' HUP INT TERM
umask 077

sw_vers
uname -smr
xcrun --sdk macosx --show-sdk-version
clang -std=c11 -Wall -Wextra -Werror -o "$work/containment" "$source_dir/containment.c"
printf '%s\n' "Shert isolation fixture sentinel" > "$work/host-sentinel"
cat > "$work/containment.sb" <<'PROFILE'
(version 1)
(deny default)
(import "dyld-support.sb")
(allow process-fork)
(allow process-exec (literal (param "PAYLOAD")))
(allow file-read* file-map-executable (literal (param "PAYLOAD")))
(allow file-read* (subpath "/usr/lib") (subpath "/System/Library/dyld"))
(allow sysctl-read
       (sysctl-name "security.mac.lockdown_mode_state" "kern.bootargs"
                    "kern.ostype" "kern.osrelease" "hw.machine"))
(allow syscall-unix)
(deny syscall-unix (syscall-number SYS_setsid SYS_setpgid SYS_posix_spawn))
PROFILE

shasum -a 256 "$work/containment" "$work/containment.sb"
"$work/containment" driver "$work/host-sentinel" "$work/containment.sb" "PAYLOAD=$work/containment"
