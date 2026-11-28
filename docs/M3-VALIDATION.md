# M3 native coverage validation

Run from the repository as root in disposable FreeBSD 15.1 `amd64` and `arm64` guests using the existing Rust and Go toolchains.

```sh
go run ./cmd/shert-validate
```

The runner builds one executable pair and runs M1, M2, and M3 against it. For targeted work use `-m1=false -m2=false`. M3 writes `validation.log` and `commands.log` under `artifacts/m3/freebsd-ARCH/`. The default image is the official FreeBSD base. `SHERT_M3_BASE_ARCHIVE` may name an OCI archive of that base for a focused offline M3 run. M1 still checks the upstream registry.

The networking gate uses the M2 host setup, including IPv4 forwarding and both Shert PF anchors. Use a test ruleset with the filter anchor evaluated before any terminating rules that would intercept the test traffic. Enable IPv6 forwarding for the external IPv6 and routed-prefix cases. The guest's main ruleset and non-Shert state are part of cleanup verification. [M2 setup](M2-VALIDATION.md)

Build on each host and push each native image under a distinct tag in the same test registry repository. On one host create and push the combined index, then pull it from an empty store and run it on each host.

```sh
shert manifest create REGISTRY/shert/check:multi \
  REGISTRY/shert/check:amd64 REGISTRY/shert/check:arm64
shert manifest inspect REGISTRY/shert/check:multi
shert manifest push REGISTRY/shert/check:multi
shert --root /path/to/empty-store pull REGISTRY/shert/check:multi
shert --root /path/to/empty-store run --rm REGISTRY/shert/check:multi
```

## Native primitive evidence

Both FreeBSD 15.1 guests passed the standalone VNET ingress probe for native PF `rdr-to`. The jailed listener observed the original peer IP for TCP and UDP on both address families. Deleting the probe's rules and killing states by label removed four owned states in each guest. The test also established that startup must wait for IPv6 duplicate-address detection. Logs are in `artifacts/m3/freebsd-{amd64,arm64}/native-probe.log`.

The arm64 application-level peer fixture also passed all four external
publishing combinations, unsolicited routed ingress denial, and outbound IPv6
with the jail's source address. See
`artifacts/m3/freebsd-arm64/peer-gate.log`.

The shared disposable registry accepted a single OCI index with two FreeBSD
manifests. Both guests pulled it into an empty store and ran a static workload
that reported the matching architecture. See `index-publish.log` under the
arm64 evidence directory and `index-pull-run.log` under both directories.

## Upstream reference probes

The FreeBSD `ocijail-0.6.1` package ran a static workload on the arm64 guest
through create, start, exec, kill, and delete in a private state directory.
The packaged executable reported version 0.6.0. The transcript is
`artifacts/m3/freebsd-arm64/reference-ocijail-run.log`.

The pinned BuildKit v0.35.1 source built for FreeBSD arm64. With FreeBSD
containerd 2.4.1 and runj, BuildKit registered a native `freebsd/arm64`
worker and copied the static payload into a scratch stage. The first RUN
failed when runj tried to mount devfs at the missing `/dev` directory.
The first solve exited 1. A second solve with an explicit `/dev` directory
exited 124 after the 90-second timeout. The temporary reference jails and
mounts were cleaned up afterward. Shert's scratch test runs a static binary
as UID 123 and GID 456 from an image built without that mountpoint.
The comparison transcripts are under `artifacts/m3/freebsd-arm64/` in the
`reference-buildkit-*.log` files.

## Verification record

The final release pairs were built on Rust 1.100.0 and Go 1.27.3. The arm64
guest used hardware virtualization. The amd64 guest used QEMU with
`OPENSSL_ia32cap=0`. The unit suite passed 40 Rust tests and the Go tests on
both guests. On macOS, `cargo test --locked`,
`GOCACHE=/private/tmp/shert-m3-gocache go test ./...`,
`cargo clippy --locked --all-targets -- -D warnings`,
`cargo fmt --all -- --check`, and `git diff --check` exited 0.

The final arm64 M1, M2, and M3 gates each exited 0. M1 took 65.17 seconds
on a retry after a GHCR blob request timed out. M2 took 161.35 seconds and
M3 took 205.25 seconds. M3 used a digest-verified archive of the official
FreeBSD base. Evidence is in `artifacts/m3/freebsd-arm64/`. The package
archive contains the same binaries identified by SHA-256 in `final-gates.log`.

The final amd64 M1, M2, and M3 gates each exited 0. M1 took 306.60 seconds,
M2 took 501.00 seconds, and M3 took 593.82 seconds. Evidence and the matching
release archive are in `artifacts/m3/freebsd-amd64/`.

The final native suites ran `go test -count=1 -timeout=30m -run='^TestM1$' -v ./validation`
and the corresponding `TestM2` and `TestM3` commands with `-timeout=90m`.
Each run set its `SHERT_M1`, `SHERT_M2`, or `SHERT_M3` gate variable, pointed
`SHERT_BIN` to the same release pair on that guest, and recorded the commands
in the evidence directory. Both final binaries also pulled the same disposable
OCI index into empty stores and ran the native image. See the
`index-pull-run-final.log` files.
