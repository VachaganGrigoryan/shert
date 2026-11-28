# Shert roadmap

## Current baseline

M1, M2, and the agreed M3 core passed their gates on FreeBSD 15.1 amd64 and arm64. [M3 verification record](M3-VALIDATION.md#verification-record) The [compatibility matrix](COMPATIBILITY.md) records planned behavior and the evidence required to claim support. The [README](../README.md) shows the intended build workflows.

FreeBSD 15.1 on `amd64` and `arm64` is the initial validation target. FreeBSD provides jails, VNET networking, and official OCI images for both architectures. Podman, Buildah, and `ocijail` provide reference implementations for comparison with Shert. [FreeBSD Handbook](https://docs.freebsd.org/en/books/handbook/containers/) · [OCI FreeBSD runtime configuration](https://github.com/opencontainers/runtime-spec/blob/v1.3.0/config-freebsd.md)

## M1 Native engine preview

- Build the Rust CLI and engine, with a Go BuildKit frontend and validation harness. Exercise the parser, OCI fixtures, and jail adapter on both target architectures. Run `cargo test --locked`, `go test ./...`, and the full guest acceptance suite for the native preview. [Implementation language decision](decisions/003-rust-engine-go-frontend.md) · [Validation procedure](M1-VALIDATION.md)
- Pull the README's FreeBSD base tag and verify each host selects the matching manifest from the upstream index. Push a FreeBSD OCI image and verify its manifest, platform, and content digests. Build the same recipe as `Shertfile` and `Dockerfile` on each architecture. Verify equivalent image configuration and filesystem contents, plus file selection and ignore-file precedence.
- Run, inspect, stop, and remove the built image's container. Compare logs and exit status with the test workload. Exercise a failed start and an interrupted cleanup. Verify recovery removes resources owned by the failed operation and preserves unrelated jails and mounts.

## M2 First Dockerfile compatibility release

- Resolve the exact `alpine:3.24.4` reference to a digest-pinned FreeBSD base for each architecture. Apply project mapping overrides, report each substitution, and record the requested reference, resolved digest, platform, and mapping revision in build metadata. [Engine and image mapping decision](decisions/001-native-engine-and-image-mapping.md)
- Build the unchanged Alpine Dockerfile from the README on both target architectures. Verify the build jail can reach its configured FreeBSD package source and the runtime jail can reach the HTTPS fixture, including DNS and TLS as needed. Verify native `curl` validates the fixture and the image metadata declares its actual FreeBSD platform. [VNET bridge networking decision](decisions/004-vnet-bridge-networking.md) · [Validation procedure](M2-VALIDATION.md)
- Exercise short and fully qualified image references, project override precedence, unmapped tags and digests, and unsupported `apk` flags, packages, and version constraints. Confirm a mixed supported and unsupported package request fails without producing a successful build layer.

## M3 Broader CLI and build coverage

- Expand Docker-style lifecycle commands and flags, registry workflows, published ports, networks, and persistent volumes. Verify signal and exit behavior, reachability, persistence across container removal, and cleanup after failures.
- Add multi-stage builds and test stage selection and cross-stage copies. Verify BuildKit features individually, including contexts, cache, and mounts as their support lands. For multi-architecture indexes, publish both FreeBSD platform entries and verify that each native host selects and runs its matching image. [Docker CLI reference](https://docs.docker.com/reference/cli/docker/) · [BuildKit](https://github.com/moby/buildkit) · [OCI image index](https://github.com/opencontainers/image-spec/blob/v1.1.1/image-index.md)

## M4 Compose and client compatibility

- Support `compose.yaml` and legacy Compose filenames. Check normalized `config` output against Docker Compose. Validate `up`, `logs`, and `down` with a two-service fixture covering service connectivity, shared network teardown, and volume persistence. [Compose Specification](https://compose-spec.github.io/compose-spec/spec.html)
- Track Engine API compatibility by version and endpoint. Verify version negotiation, representative lifecycle calls, and streaming behavior with unmodified Docker clients before documenting a version as supported. [Docker Engine API](https://docs.docker.com/reference/api/engine/)
