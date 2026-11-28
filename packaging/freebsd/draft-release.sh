#!/bin/sh
set -eu

fail() {
	printf '%s\n' "$*" >&2
	exit 1
}

[ "$#" -eq 3 ] || fail "usage: sh draft-release.sh VERSION COMMIT ARTIFACT_DIRECTORY"
version=$1
commit=$2
artifacts=$(CDPATH= cd -- "$3" && pwd -P)

printf '%s\n' "$version" | grep -Eq '^[0-9]+\.[0-9]+\.[0-9]+$' ||
	fail "invalid release version"
printf '%s\n' "$commit" | grep -Eq '^[a-f0-9]{40}$' ||
	fail "invalid source commit"
tag="v$version"
[ "${GH_REPO:-}" = "VachaganGrigoryan/shert" ] || fail "unexpected release repository"
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
trap 'exit 1' HUP INT TERM
mkdir "$work/assets" "$work/download"

for arch in amd64 arm64; do
	name="shert-$version-freebsd-15.1-$arch.pkg"
	built="$artifacts/freebsd-$arch-package"
	tested="$artifacts/freebsd-$arch-smoke"
	[ -s "$built/$name" ] || fail "missing $name"
	cp -- "$built/$name" "$work/assets/$name"
	digest=$(sha256sum "$work/assets/$name" | cut -d ' ' -f 1)
	printf '%s %s %s %s\n' "$commit" "$arch" "$version" "$digest" > "$work/expected.receipt"
	cmp "$work/expected.receipt" "$built/package.receipt"
	cmp "$work/expected.receipt" "$tested/smoke.receipt"
	printf '%s  %s\n' "$digest" "$name" >> "$work/assets/SHA256SUMS"
done

verify_remote_tag() {
	tag_refs=$(git ls-remote --tags "https://github.com/$GH_REPO.git" "refs/tags/$tag" "refs/tags/$tag^{}")
	tag_commit=$(printf '%s\n' "$tag_refs" | awk '
		$2 ~ /\^\{\}$/ { peeled = $1; next }
		{ direct = $1 }
		END { print (peeled ? peeled : direct) }
	')
	[ "$tag_commit" = "$commit" ] || fail "remote tag $tag no longer identifies verified commit $commit"
}

# Enumerate authenticated releases so a network/API error cannot be mistaken
# for an absent draft and an existing partial draft cannot be replaced.
existing=$(gh api --paginate "repos/$GH_REPO/releases?per_page=100" \
	--jq ".[] | select(.tag_name == \"$tag\") | .id")
[ -z "$existing" ] || fail "release $tag already exists; follow the draft recovery instructions"

cat > "$work/notes.md" <<NOTES
Shert $version for FreeBSD 15.1 amd64 and arm64.

The packages install the Shert engine, its paired frontend, and the optional
boot service for prepared Compose projects. Both packages passed installation,
doctor, and native jail smoke checks in fresh FreeBSD guests.

[Installation and package checksums](https://github.com/$GH_REPO/blob/$commit/docs/INSTALL.md) ·
[Compatibility matrix](https://github.com/$GH_REPO/blob/$commit/docs/COMPATIBILITY.md) ·
[Build and smoke results](https://github.com/$GH_REPO/actions/runs/$GITHUB_RUN_ID)

Source commit: $commit
NOTES

amd64="shert-$version-freebsd-15.1-amd64.pkg"
arm64="shert-$version-freebsd-15.1-arm64.pkg"
verify_remote_tag
gh release create "$tag" --verify-tag --draft --title "Shert $tag" \
	--notes-file "$work/notes.md" "$work/assets/$amd64" \
	"$work/assets/$arm64" "$work/assets/SHA256SUMS"

gh release view "$tag" --json tagName,isDraft,isPrerelease,assets > "$work/release.json"
jq -e --arg tag "$tag" --arg amd64 "$amd64" --arg arm64 "$arm64" \
	'.tagName == $tag and .isDraft and (.isPrerelease | not) and
	 ([.assets[].name] | sort) == (["SHA256SUMS", $amd64, $arm64] | sort)' \
	"$work/release.json" > /dev/null
gh release download "$tag" --dir "$work/download" \
	--pattern "$amd64" --pattern "$arm64" --pattern SHA256SUMS
cmp "$work/assets/SHA256SUMS" "$work/download/SHA256SUMS"
(cd "$work/download" && sha256sum --check --strict SHA256SUMS)
verify_remote_tag
