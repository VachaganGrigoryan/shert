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

## macOS stability follow-up

The latest local candidate was verified on Apple Silicon macOS 27.2.1
build `26B131`. The installed CLI gate includes live `wait` on a long store
path. The installed Compose gate checks loopback HTTP, logs, volume
persistence and teardown. Space built from a clean source snapshot using
its pinned Node and frozen Bun lockfile. Its existing offline exoplanet
response supplied five records, and teardown released the test port.

Run the native registry gate against the same extracted package. It uses
a disposable loopback registry to verify push, mixed-platform selection,
rejection of a Linux manifest, a multi-stage build from a digest-pinned
Darwin base and a Compose launch from a digest-pinned service image.

```sh
SHERT_MACOS_REGISTRY_BINARY="$out/installed/shert" \
    go test ./validation -run '^TestDarwinRegistry$' -count=1 -v
```

Record the preview candidate hashes and logs in `artifacts/m5.1/macos-arm64/`.
The [macOS checks workflow](../.github/workflows/macos.yml) builds and packages
a preview artifact for verification. Physical Mac gates determine which
versions Shert supports.

The focused FreeBSD regression passed on 15.1 `arm64` and `amd64`.
The native Rust executables passed 74 tests on each architecture, and
`TestM1` passed registry round-trip, lifecycle and recovery. The
before/after `jls -d name` inventories matched on both guests.

### Supported launcher feasibility

Run the probes from a regular user's logged-in Apple Silicon session with Xcode
command-line tools. Each exits `0` when that probe passes, `1` for an observed
gate failure and `2` for incomplete verification. The ownership probe registers
and removes a temporary job in the current user's GUI `launchd` domain.

```sh
sh validation/macos/launchd-ownership.sh
sh validation/macos/app-sandbox.sh /path/to/Space/build/shert/node
```

Use the Node executable produced by Space's `scripts/prepare-shert.sh`.
The access probe checks the pinned arm64 version and preserves the original
signature-bearing payload bytes. Both probes use ad hoc signing by default.
Set `SHERT_M52_SIGNING_IDENTITY` to an available Developer ID Application
identity to repeat with that signing profile.

**Process ownership failed on macOS 27.2.1 (26B131).** The job denied an
outside file that the controller could read. `launchd` removed the live worker
in the job's process group within 32 ms of the guardian `SIGKILL` request, and
the unrelated control process survived. A forked child could call `setsid` or
`setpgid`, and the inheriting helper could start in a new group via
`posix_spawn`. The documented cleanup applies to the job's own group, so this
design cannot prove whole-workload cleanup. The probe exited `1`. Raw output is in
`artifacts/m5.2/macos-arm64/launchd-ownership.log`.
[Apple `launchd.plist` reference](https://github.com/apple-oss-distributions/launchd/blob/main/man/launchd.plist.5)

**Staged executable access failed on the same host.** Two live apps with
distinct signing identities could read and write their own state. Both were
denied reads and writes to their peer's state. The embedded inheriting helper
preserved exit `37` and verified host-file and direct loopback TCP denial.
The standalone fixture and the signed Space Node v22.23.5 both ran on the host.
In App Sandbox storage, execution of both byte-identical copies was denied,
whether staged by the sandboxed app or written by the host to a file descriptor
opened by the app. The probe exited `1`. Raw output is in
`artifacts/m5.2/macos-arm64/app-sandbox-access.log`.
[Apple App Sandbox file access](https://developer.apple.com/documentation/security/accessing-files-from-the-macos-app-sandbox)

The earlier ad hoc App Sandbox trial found that the embedded inheriting helper
ran with host-file and TCP denial, while both staged Mach-O executables were
denied execution. Two launches under the same signing identity could read the
same state, and a child survived the launcher. That probe exited `1` and its
output remains in `artifacts/m5.2/macos-arm64/app-sandbox.log`.

The macOS 27 SDK exposes a descendant-scoped Endpoint Security client. It
requires an Apple-managed entitlement, and the documented interface supplies
no operation to terminate the entire workload as a unit. Developer ID
verification is pending because the test Mac had no usable signing identity.
The failed ownership gate blocked integration and the replacement's installed
Space and reboot gates. The existing opt-in developer preview remains available.
[Apple Endpoint Security descendant client](https://developer.apple.com/documentation/endpointsecurity/es_new_descendants_client(_:_:))

### M5.3 developer lifecycle and Compose

Run the installed pair on a physical Apple Silicon Mac as a regular user.
Use the packaged engine and frontend from the build above.

```sh
sh validation/macos/lifecycle-compose.sh "$out/installed/shert" "$out/installed/shert-frontend"
```

The two-service fixture uses a native executable to check readiness in a
named volume and a loopback relay to verify port ownership. It exercises
foreground interruption, prepared start and stop, `exec -T`, attach with
stdin and EOF, signal delivery, restart, and health checks that fail or time
out. The fixture uses a disposable store. Set `SHERT_M53_EVIDENCE` to a fresh
absolute directory to retain the logs from a passing run.

Run Space from a clean source snapshot in a separate store. Choose an unused
`SPACE_PORT`. Verify HTTP and the offline exoplanet response before and after
prepared stop and start. Check that foreground interruption stops the watched
run, then remove the project and verify that its relay port is free.

Record native macOS evidence under `artifacts/m5.3/macos-arm64/`. On FreeBSD
15.1 `arm64` and `amd64`, verify the installed candidate using `TestM4`,
`TestM41`, and `TestM42` with the archived pairs and host setup described in
the corresponding FreeBSD validation guides. Run the five `TestM4` subtests
separately when using a ten-minute test timeout. On the emulated `amd64`
guest, the native and stock Compose subtests together took more than eleven
minutes in the M4.2 reference run.

On Apple Silicon macOS 27.2.1 build `26B131`, the packaged engine and frontend
passed `containment.sh`, `smoke.sh`, `compose-smoke.sh`, and
`lifecycle-compose.sh`, each with exit `0`. The lifecycle fixture verified
rollback and a generation replacement during foreground shutdown. A stop
blocked by an action lock returned cleanup-pending exit `125` after 15,027 ms.
When a supervisor died, exec and its descendants drained and foreground Compose
finished after verifying cleanup.
Space passed the foreground, `ps`, `exec -T`, source-free prepared lifecycle,
and teardown checks with Node v22.23.5. Both HTTP paths passed, including the
five-record offline exoplanet response. The archive, hashes, command logs,
and per-case exits are under `artifacts/m5.3/macos-arm64/reviewed/`.

The installed FreeBSD 15.1 candidate passed `TestM41`, `TestM42`, and each
of the five M4 subtests on `arm64` and `amd64`. Both guests returned to their
original engine and frontend hashes and empty jail inventories. The earlier
combined M4 runs hit the ten-minute suite deadline. The separately timed
runs passed on the reviewed source and package pairs. Evidence and packages
are under `artifacts/m5.3/freebsd-{arm64,amd64}/reviewed/`.

## FreeBSD regression and preview publication

Run the documented [M4.1](M4.1-VALIDATION.md) and [M4.2](M4.2-VALIDATION.md)
installed and reboot gates using candidate packages on FreeBSD 15.1
`amd64` and `arm64`. Run M1–M4 against the same installed engine/frontend
pair using `cmd/shert-validate` as shown in the M4.2 procedure. Check a
separate store created by the actual v0.1.0 pair and compare the pre/post
`jls -d name` inventories on each guest.

Publish Apple Silicon developer builds under separate `macos-preview-*`
prerelease tags. Publish after the target-native and FreeBSD gates pass.
Attach the exact tested archive and `SHA256SUMS`, then check the public
downloads before updating the Homebrew formula.
