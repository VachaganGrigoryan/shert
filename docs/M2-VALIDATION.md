# M2 Dockerfile compatibility validation

Run in the same two local FreeBSD 15.1 UTM guests as [M1](M1-VALIDATION.md), with the same toolchains. The guests need internet access for Docker Hub, the FreeBSD package source, and the HTTPS fixture. Run from the repository checkout as root inside each guest.

```sh
go run ./cmd/shert-validate
```

The command builds the preview pair, runs the unit suites and the M1 gate, then runs the M2 gate (`TestM2`) with the same binaries. `-m2=false` skips M2. Set `SHERT_M2_HTTPS_URL` to change the HTTPS fixture. The default is `https://www.freebsd.org/`. M1 evidence goes to `artifacts/m1/freebsd-ARCH/` and M2 evidence to `artifacts/m2/freebsd-ARCH/`. Each directory has `validation.log` and `commands.log`. A release requires a passing run in both guests.

The gate changes host network state, so run it only in disposable test guests. Its first step is logged in `commands.log`. It loads `pf`, `if_bridge`, and `if_epair` and sets `net.inet.ip.forwarding=1`. If pf is disabled, it loads a ruleset with `nat-anchor "shert/*"`, `anchor "shert/*"`, and `pass all`, then enables pf. If pf is already enabled without the anchor, the gate fails and prints the lines to add. It does not edit files in `/etc`.

The suite covers:

- **Compatibility image.** Build `images/alpine-3.24.4` with `--network bridge` and push it to a disposable loopback registry. Write a fixture `shert-images.toml` that maps `alpine:3.24.4` to the pushed digest for the host architecture.
- **README Dockerfile.** Build the unchanged Alpine recipe from the README as `Dockerfile` with `--network bridge`. Check the reported substitution and the `dev.shert.mapping.requested`, `resolved`, `platform`, and `revision` manifest annotations. Check the OCI base digest and the config platform. Check that the new layer has no `var/cache/pkg/` entries, no `var/db/pkg/repos/` entries, and no `etc/resolv.conf` change.
- **Runtime network.** `curl` reaches the HTTPS fixture with HTTP 200 under `--network bridge` and fails under `--network none`. `inspect` records the network mode.
- **Build arguments.** `ARG BASE=alpine:3.24.4` and `FROM $BASE` build with the default and with `--build-arg BASE=docker.io/library/alpine:3.24.4`, and both resolve to the same digest. An unused `--build-arg` prints a warning.
- **Negative cases.** `alpine:3.20`, `alpine@sha256:` followed by 64 zeros, and `quay.io/library/alpine:3.24.4` fail with a message naming the reference, and the tag stays absent. `apk add curl`, `apk add --no-cache -U curl`, `apk add --no-cache curl=8.0`, and `apk add --no-cache curl wget` fail in the shim, and the existing tag keeps its digest.
- **Recovery.** The gate kills a bridge build during a `RUN`. After recovery, no epair with a `shert:` description and no Shert jail remains, and an unrelated epair created by the test survives. `shert0` and the `shert/nat` anchor are shared and may remain.

## Verification record

TODO: record both guest runs after they pass.
