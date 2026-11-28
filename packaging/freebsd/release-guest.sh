#!/bin/sh
set -eu

fail() {
	printf '%s\n' "$*" >&2
	exit 1
}

[ "$#" -ge 5 ] || fail "usage: sh release-guest.sh build|pack|smoke ARCH VERSION COMMIT DIRECTORY [PAIR_DIRECTORY]"
mode=$1
arch=$2
version=$3
commit=$4
directory=$5
case "$mode:$#" in
	build:5|smoke:5|pack:6) ;;
	*) fail "unexpected release guest arguments" ;;
esac

[ "$(uname -s)" = FreeBSD ] && [ "$(id -u)" -eq 0 ] ||
	fail "run as root on a FreeBSD guest"
case "$(freebsd-version -u)" in
	15.1-RELEASE*) ;;
	*) fail "expected FreeBSD 15.1 userland" ;;
esac
case "$arch:$(uname -m)" in
	amd64:amd64)
		rust_target=x86_64-unknown-freebsd
		abi=FreeBSD:15:amd64
		rust_sha=d8c318ec585d21421e368d1f5c9961410612e9a3936523ed51fe01558ae2ebbb
		go_sha=c15c88d07d6b2d2db5df7b65d9b9c73d631ac4e787da04e2bef2a5b6952c2cbb
		;;
	arm64:arm64|arm64:aarch64)
		rust_target=aarch64-unknown-freebsd
		abi=FreeBSD:15:aarch64
		rust_sha=911a958980eef6c1bbae4711ba77d4907ae904975fd42bd1056e0c76c64dab74
		go_sha=cca2dd0aa1cf6df18df55762ee9fe6ee31c77ebcfc51e8c635d333e14aa9e2c1
		;;
	*) fail "guest architecture does not match target $arch" ;;
esac
printf '%s\n' "$version" | grep -Eq '^[0-9]+\.[0-9]+\.[0-9]+$' ||
	fail "invalid release version"
printf '%s\n' "$commit" | grep -Eq '^[a-f0-9]{40}$' ||
	fail "invalid source commit"

# Keep toolchains, build products and jails on the guest filesystem. Only the
# package and its test evidence go back through the workflow's rsync workspace.
work=$(mktemp -d /var/tmp/shert-release.XXXXXXXX)
trap 'rm -rf -- "$work"' EXIT
trap 'exit 1' HUP INT TERM
mkdir -p -- "$directory"
directory=$(CDPATH= cd -- "$directory" && pwd -P)
package="shert-$version-freebsd-15.1-$arch.pkg"
package_path="$directory/$package"

bootstrap_pkg() {
	if ! pkg -N; then
		pkg bootstrap -y
	fi
	[ "$(pkg config ABI)" = "$abi" ] || fail "expected package ABI $abi"
}

download() {
	url=$1
	output=$2
	expected_sha=$3
	fetch -T 120 -o "$output" "$url"
	[ "$(sha256 -q "$output")" = "$expected_sha" ] ||
		fail "archive SHA-256 mismatch for $url"
}

write_receipt() {
	printf '%s %s %s %s\n' "$commit" "$arch" "$version" "$1" > "$2"
}

package_pair() {
	pair=$1
	[ "$("$pair/shert" version)" = "shert $version" ] ||
		fail "built engine version differs from $version"
	mkdir "$work/package"
	sh packaging/freebsd/package.sh "$pair" "$work/package"
	mv "$work/package/shert-$version.pkg" "$package_path"
	[ "$(pkg query -F "$package_path" '%n %v')" = "shert $version" ] ||
		fail "package manifest version differs from $version"
	write_receipt "$(sha256 -q "$package_path")" "$directory/package.receipt"
}

check_runtime() {
	shert=/usr/local/bin/shert
	[ -x "$shert" ] && [ -x /usr/local/bin/shert-frontend ] ||
		fail "the engine and frontend were not both installed"
	[ "$(pkg query '%n %v' shert)" = "shert $version" ] ||
		fail "installed package version differs from $version"
	[ "$("$shert" version)" = "shert $version" ] || fail "installed version differs from $version"
	pkg info -l shert
	ldd "$shert"
	mkdir "$work/context"
	install -m 0755 /rescue/echo "$work/context/echo"
	cat > "$work/context/Shertfile" <<'RECIPE'
FROM scratch
COPY echo /echo
CMD ["/echo", "hello from Shert"]
RECIPE
	jails_before=$(jls -d name)
	"$shert" --root "$work/store" doctor
	"$shert" --root "$work/store" build -t shert-release-smoke "$work/context"
	[ "$("$shert" --root "$work/store" run --rm shert-release-smoke)" = "hello from Shert" ] ||
		fail "unexpected smoke output from the FreeBSD jail"
	[ "$(jls -d name)" = "$jails_before" ] ||
		fail "jail inventory changed after the smoke workload"
	printf '%s\n' "hello from Shert"
}

case "$mode" in
	build)
		bootstrap_pkg
		rust_archive="rust-1.100.0-$rust_target"
		download "https://static.rust-lang.org/dist/2026-11-12/$rust_archive.tar.xz" "$work/rust.tar.xz" "$rust_sha"
		tar -xf "$work/rust.tar.xz" -C "$work"
		sh "$work/$rust_archive/install.sh" --prefix="$work/rust" \
			--components="rustc,cargo,rust-std-$rust_target" --disable-ldconfig
		rm -rf -- "$work/$rust_archive" "$work/rust.tar.xz"
		download "https://go.dev/dl/go1.27.3.freebsd-$arch.tar.gz" "$work/go.tar.gz" "$go_sha"
		tar -xf "$work/go.tar.gz" -C "$work"
		rm -- "$work/go.tar.gz"
		PATH="$work/rust/bin:$work/go/bin:$PATH"
		export PATH CARGO_HOME="$work/cargo" CARGO_TARGET_DIR="$work/target" CARGO_INCREMENTAL=0
		export GOPATH="$work/gopath" GOCACHE="$work/gocache" GOTOOLCHAIN=local OPENSSL_DIR=/usr
		freebsd-version -ku
		rustc --version
		cargo --version
		go version
		cargo test --release --locked
		go test -mod=readonly ./...
		cargo build --release --locked
		go build -mod=readonly -trimpath -o "$CARGO_TARGET_DIR/release/shert-frontend" ./cmd/shert-dockerfile
		package_pair "$CARGO_TARGET_DIR/release"
		;;
	pack)
		[ "$arch" = arm64 ] || fail "cross-built pairs are only used for arm64"
		bootstrap_pkg
		freebsd-version -ku
		pair_directory=$(CDPATH= cd -- "$6" && pwd -P)
		chmod 0755 "$pair_directory/shert" "$pair_directory/shert-frontend" \
			"$pair_directory/shert-release-tests"
		"$pair_directory/shert-release-tests"
		package_pair "$pair_directory"
		;;
	smoke)
		bootstrap_pkg
		freebsd-version -ku
		if pkg info -e shert; then
			fail "the smoke guest must start without Shert installed"
		fi
		hash=$(sha256 -q "$package_path")
		write_receipt "$hash" "$work/expected.receipt"
		cmp "$work/expected.receipt" "$directory/package.receipt"
		pkg add "$package_path"
		check_runtime
		write_receipt "$hash" "$directory/smoke.receipt"
		;;
esac
