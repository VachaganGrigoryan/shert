# M5 Apple Silicon preview validation

Run the macOS checks from a regular user session on the target Mac. The
containment fixture needs to initialize Seatbelt itself. Use the same native
engine and frontend for packaging and the tests.

```sh
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
go test ./...
cargo build --locked --release
go build -mod=readonly -trimpath -o target/release/shert-frontend ./cmd/shert-dockerfile
out="$PWD/artifacts/m5/macos-arm64"
sh packaging/macos/package.sh "$PWD/target/release" "$out/package"
(cd "$out/package" && shasum -a 256 -c SHA256SUMS)
mkdir -p "$out/installed"
tar -xzf "$out/package/shert-0.1.0-macos-arm64.tar.gz" -C "$out/installed"
sh validation/macos/containment.sh
sh validation/macos/smoke.sh "$out/installed/shert" "$out/installed/shert-frontend"
sh validation/macos/compose-smoke.sh "$out/installed/shert" "$out/installed/shert-frontend"
```

Retain the exact command exits, source identity, macOS build, and archive
and executable hashes in `artifacts/m5/`. The containment gate verifies
fork/exec, denied detachment, cleanup during a concurrent fork loop, cleanup
after supervisor death, and survival of an unrelated control process. The
installed CLI gate exercises two build `RUN` steps, archive save/load,
stdout and stderr, exact exits, two container instances, host-file and
cross-instance denial, inherited descriptors above the current file limit,
direct TCP denial, and refusal to execute if sandbox entry fails. The Compose
gate verifies loopback HTTP through the inherited Unix listener, both log
streams, retained volume data across recreation, and port release.

The CLI uses a separate Darwin store and a bounded, enforced process group
for each workload. If the guardian cannot prove cleanup, the instance remains
recorded as pending. Keep that record for diagnosis. The preview supports
`fork` and image-local `exec`. It blocks job control and `posix_spawn`.

## FreeBSD regression and preview publication

Run the documented [M4.1](M4.1-VALIDATION.md) and [M4.2](M4.2-VALIDATION.md)
installed and reboot gates using candidate packages on FreeBSD 15.1
`amd64` and `arm64`. Run M1–M4 against the same installed engine/frontend
pair using `cmd/shert-validate` as shown in the M4.2 procedure. Check a
separate store created by the actual v0.1.0 pair and compare the pre/post
`jls -d name` inventories on each guest.

The GitHub developer preview has its own `macos-preview-1` prerelease tag.
Publish after the target-native and FreeBSD gates pass. Attach the exact
archive tested above and `SHA256SUMS`, then check the public downloads.
