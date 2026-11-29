#!/bin/sh
set -eu

if [ "$#" -ne 2 ]; then
    printf '%s\n' 'usage: sh packaging/macos/package.sh PAIR_DIRECTORY OUTPUT_DIRECTORY' >&2
    exit 2
fi
if [ "$(uname -sm)" != 'Darwin arm64' ] || [ "$(id -u)" -eq 0 ]; then
    printf '%s\n' 'Run on Apple Silicon macOS as a regular user.' >&2
    exit 1
fi

pair=$(CDPATH='' cd -- "$1" && pwd -P)
mkdir -p "$2"
output=$(CDPATH='' cd -- "$2" && pwd -P)
project=$(CDPATH='' cd -- "$(dirname -- "$0")/../.." && pwd -P)
workspace=$(mktemp -d /private/tmp/shert-macos-package.XXXXXXXX)
trap 'rm -rf -- "$workspace"' EXIT
trap 'exit 1' HUP INT TERM

for executable in shert shert-frontend; do
    test -x "$pair/$executable"
    test "$(lipo -archs "$pair/$executable")" = arm64
    install -m 0755 "$pair/$executable" "$workspace/$executable"
done
install -m 0644 "$project/LICENSE" "$workspace/LICENSE"
install -m 0644 "$project/docs/INSTALL-MACOS.md" "$workspace/INSTALL-MACOS.md"
version=$("$workspace/shert" version)
version=${version#shert }
case "$version" in
    ''|*[!0-9.]*) printf '%s\n' 'Invalid version from shert version.' >&2; exit 1 ;;
esac
asset="shert-$version-macos-arm64.tar.gz"
COPYFILE_DISABLE=1 tar -czf "$output/$asset" -C "$workspace" shert shert-frontend LICENSE INSTALL-MACOS.md
(cd "$output" && shasum -a 256 "$asset" > SHA256SUMS && shasum -a 256 -c SHA256SUMS)
printf '%s\n' "$output/$asset"
