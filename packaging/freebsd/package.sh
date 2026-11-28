#!/bin/sh
set -eu

if [ "$#" -ne 2 ]; then
	echo "usage: sh packaging/freebsd/package.sh PAIR_DIR OUTPUT_DIR" >&2
	exit 2
fi

if [ "$(uname -s)" != FreeBSD ] || [ "$(id -u)" -ne 0 ]; then
	echo "build the package as root on a native FreeBSD 15.1 guest" >&2
	exit 1
fi
case "$(freebsd-version -u)" in
	15.1-RELEASE*) ;;
	*) echo "the package build requires FreeBSD 15.1-RELEASE userland" >&2; exit 1 ;;
esac
abi=$(pkg config ABI)
case "$abi" in
	FreeBSD:15:amd64|FreeBSD:15:aarch64) ;;
	*) echo "unsupported FreeBSD package ABI: $abi" >&2; exit 1 ;;
esac

script_dir=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd -P)
pair=$(CDPATH= cd -- "$1" && pwd -P)
mkdir -p -- "$2"
out=$(CDPATH= cd -- "$2" && pwd -P)
if [ ! -f "$pair/shert-frontend" ] || [ ! -x "$pair/shert-frontend" ]; then
	echo "missing executable $pair/shert-frontend" >&2
	exit 1
fi
version_output=$("$pair/shert" version)
version=${version_output#shert }
case "$version" in
	''|*[!A-Za-z0-9._+-]*) echo "invalid Shert version: $version_output" >&2; exit 1 ;;
esac
if [ "$version" = "$version_output" ]; then
	echo "expected a Shert version, got: $version_output" >&2
	exit 1
fi

work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
trap 'exit 1' HUP INT TERM
stage="$work/stage"
license_dir=/usr/local/share/licenses/shert
install -d -o root -g wheel -m 0755 \
	"$stage/usr/local/bin" "$stage/usr/local/etc/rc.d" "$stage$license_dir"
install -o root -g wheel -m 0555 "$pair/shert" "$pair/shert-frontend" "$stage/usr/local/bin"
install -o root -g wheel -m 0555 "$script_dir/shert_projects" "$stage/usr/local/etc/rc.d"
install -o root -g wheel -m 0444 "$script_dir/../../LICENSE" "$stage$license_dir/LICENSE"

cat >"$work/manifest" <<EOF
name: "shert"
version: "$version"
origin: "sysutils/shert"
comment: "Native FreeBSD container engine and OCI image builder"
desc: "Build OCI images, run FreeBSD workloads in jails, and manage Shert Compose projects."
maintainer: "Shert project"
www: "https://github.com/VachaganGrigoryan/shert"
prefix: "/usr/local"
abi: "$abi"
categories: ["sysutils"]
licenses: ["Apache-2.0"]
licenselogic: "single"
files: {
	"/usr/local/bin/shert": "-"
	"/usr/local/bin/shert-frontend": "-"
	"/usr/local/etc/rc.d/shert_projects": "-"
	"$license_dir/LICENSE": "-"
}
directories: {
	"$license_dir": "n"
}
EOF

pkg create -M "$work/manifest" -r "$stage" -o "$out"
printf '%s\n' "$out/shert-$version.pkg"
