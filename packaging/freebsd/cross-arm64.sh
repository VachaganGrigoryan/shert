#!/bin/sh
set -eu

if [ "$#" -ne 1 ]; then
	printf '%s\n' "usage: sh cross-arm64.sh OUTPUT_DIR" >&2
	exit 2
fi
case "$(uname -s):$(uname -m)" in
	Linux:aarch64|Linux:arm64) ;;
	*) printf '%s\n' "the cross-build requires an ARM64 Linux host" >&2; exit 1 ;;
esac
for command in curl rustup clang ld.lld jq sha256sum tar; do
	command -v "$command" > /dev/null || {
		printf 'missing cross-build tool %s\n' "$command" >&2
		exit 1
	}
done

mkdir -p -- "$1"
output=$(CDPATH= cd -- "$1" && pwd -P)
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
trap 'exit 1' HUP INT TERM
rust_version=1.100.0
target=aarch64-unknown-freebsd

download() {
	url=$1
	file=$2
	hash=$3
	curl --fail --silent --show-error --location --retry 2 --connect-timeout 15 \
		--max-time 120 -o "$file" "$url"
	printf '%s  %s\n' "$hash" "$file" | sha256sum --check --strict
}

rustup toolchain install "$rust_version" --profile minimal --target "$target"
rustup run "$rust_version" rustc --version
rustup run "$rust_version" cargo --version

download https://download.freebsd.org/releases/arm64/aarch64/15.1-RELEASE/base.txz \
	"$work/base.txz" 5b7a46a0abfbe23a1d4454b5600e2efcfce16b705bc7e9c851c37470c035ef98
sysroot="$work/sysroot"
mkdir "$sysroot"
tar -xf "$work/base.txz" -C "$sysroot" --no-same-owner ./lib ./usr/lib ./usr/include
rm -- "$work/base.txz"

cat > "$work/freebsd-cc" <<'LINKER'
#!/bin/sh
exec clang --target=aarch64-unknown-freebsd15.1 \
	--sysroot="$SHERT_FREEBSD_SYSROOT" -fuse-ld=lld "$@"
LINKER
chmod +x "$work/freebsd-cc"
export SHERT_FREEBSD_SYSROOT="$sysroot"
export CARGO_TARGET_AARCH64_UNKNOWN_FREEBSD_LINKER="$work/freebsd-cc"
export CC_aarch64_unknown_freebsd="$work/freebsd-cc"
export AARCH64_UNKNOWN_FREEBSD_OPENSSL_DIR="$sysroot/usr"
export CARGO_TARGET_DIR="$work/target" CARGO_INCREMENTAL=0

rustup run "$rust_version" cargo build --release --locked --target "$target"
rustup run "$rust_version" cargo test --release --locked --target "$target" \
	--no-run --message-format=json-render-diagnostics > "$work/test-artifacts.jsonl"
tests=$(jq -ers '[
	.[] | select(.reason == "compiler-artifact" and .target.name == "shert"
		and .target.kind == ["bin"] and .profile.test and .executable != null)
	] | if length == 1 then .[0].executable else error("expected one Shert test executable") end
	' "$work/test-artifacts.jsonl")

download https://go.dev/dl/go1.27.3.linux-arm64.tar.gz \
	"$work/go.tar.gz" a06e99309dbcbdca1a8ccd2282c3ee146e55930886e26b4f1193269587165f49
tar -xf "$work/go.tar.gz" -C "$work"
"$work/go/bin/go" version
env GOOS=freebsd GOARCH=arm64 CGO_ENABLED=0 GOTOOLCHAIN=local \
	"$work/go/bin/go" build -mod=readonly -trimpath -o "$output/shert-frontend" ./cmd/shert-dockerfile
install -m 0755 "$CARGO_TARGET_DIR/$target/release/shert" "$output/shert"
install -m 0755 "$tests" "$output/shert-release-tests"
file "$output/shert" "$output/shert-frontend" "$output/shert-release-tests"
