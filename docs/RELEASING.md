# FreeBSD releases

The [FreeBSD release workflow](../.github/workflows/release-freebsd.yml) builds
and smoke-tests native FreeBSD 15.1 packages for amd64 and arm64. The amd64
build runs in a matching FreeBSD guest. A GitHub-hosted Ubuntu runner
cross-compiles the arm64 engine and frontend with pinned toolchains and a
FreeBSD 15.1 sysroot. A matching FreeBSD arm64 guest runs the native Rust
tests and creates the package. Each Actions job has a ten-minute limit.

Each architecture has a separate fresh FreeBSD guest for its smoke test.
The guest receives the package and verification data and runs a native
scratch image with the installed Shert binaries. It also checks that the jail
is cleaned up. Both package smoke tests must pass before the draft job runs.

## Validate a candidate

Land the candidate on `main`. Its Cargo package version is the release
version. Keep the package builder, paired frontend, and workflow at the same
commit. Dispatch the workflow for that ref, and inspect both builds and both
fresh-guest checks.

```sh
git fetch origin main
candidate=$(git rev-parse origin/main)
gh workflow run release-freebsd.yml --ref main
gh run list --workflow release-freebsd.yml --event workflow_dispatch --limit 5
gh run watch RUN_ID --exit-status
test "$(gh run view RUN_ID --json headSha --jq .headSha)" = "$candidate"
gh run download RUN_ID --dir release-artifacts
```

Copy the matching package and both receipts to an empty directory on each
disposable FreeBSD host. Apply the host and ABI checks from the
[installation guide](INSTALL.md), then run the following as root. Use the
reviewed candidate SHA and version, and set `arch` to `amd64` or `arm64`.

```sh
(
    set -eu
    candidate=REVIEWED_COMMIT_SHA
    version=0.1.0
    arch=amd64
    asset="shert-$version-freebsd-15.1-$arch.pkg"
    receipt="$candidate $arch $version $(sha256 -q "$asset")"
    test "$(cat package.receipt)" = "$receipt"
    test "$(cat smoke.receipt)" = "$receipt"
    pkg add "./$asset"
    pkg info -l shert
    /usr/local/bin/shert version
    /usr/local/bin/shert doctor
)
```

For a release that changes
runtime behavior, rerun the affected installed suites against the exact
candidate package hashes. Include the reboot gate when startup, shutdown,
or saved projects change. The
[M4.2 verification record](M4.2-VALIDATION.md#verification-record) covers the
existing engine and frontend behavior. Record the candidate commit, package
hashes, and exit statuses for any additional suite.

## Create and review the draft

Tag the reviewed commit on `main` with the version in `Cargo.toml`.
For the first release, the version is `0.1.0`.

```sh
git tag -a v0.1.0 "$candidate" -m 'Shert 0.1.0 for FreeBSD'
git push origin refs/tags/v0.1.0
gh run list --workflow release-freebsd.yml --event push --limit 5
gh run watch RUN_ID --exit-status
gh release view v0.1.0
```

Keep release tags at their original commits. The tag run builds and tests
both packages again. Its draft must target the
tagged commit and contain two packages and `SHA256SUMS`. Compare the
downloaded draft assets with the tag run's package hashes. If additional
regression tests are required, use the packages from this tag run.
Review the notes, supported platforms, and install guide before publishing
the draft as a regular GitHub release. After publishing, verify the public
release page and both package downloads.

If draft creation fails during upload, inspect the existing draft. Recover
only missing attachments from the original successful tag run. Verify both
packages against their package and smoke receipts using the candidate check
above, then place the packages in one directory and recreate `SHA256SUMS`
with `sha256sum` on Linux, listing the amd64 filename before the arm64
filename. Compare each existing draft attachment with the recovered files
before adding anything. Upload the missing filenames with
`gh release upload TAG FILE...`, then download the complete set and verify
its hashes. Keep an existing published release intact and use a new version
for corrected packages.

## Maintain the wiki

The Markdown in [docs/wiki](wiki/) is the source for Shert's small GitHub wiki.
After updating it on `main`, clone the project's wiki repository, copy the
changed pages, and commit and push them to the wiki's default branch. Check
the public wiki links and sidebar after each update. Keep installation and
usage commands in the versioned repository guides.
