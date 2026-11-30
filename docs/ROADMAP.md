# Shert roadmap

## Current baseline

M1–M4 passed on FreeBSD 15.1 `amd64` and `arm64`. Each guest ran all four gates with the same release binary pair. The commands, exit statuses, and binary digests are in `artifacts/m4/freebsd-{arm64,amd64}/final-gates.log`. [M4 verification record](M4-VALIDATION.md#verification-record)

M4.2 passed the FreeBSD native build, Compose, and reboot gates on both architectures. M5 shipped an Apple Silicon developer preview. The follow-up milestones cover a stable native macOS release for local development. [M4.2 verification record](M4.2-VALIDATION.md#verification-record) · [Compatibility matrix](COMPATIBILITY.md) · [Build workflows](../README.md)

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

- The native Compose and client compatibility gate passed on FreeBSD 15.1 amd64 and arm64. It covers normalized configuration, native builds, service discovery, foreground and detached sessions, live logs, and volume persistence. The FreeBSD Docker Compose port runs the prebuilt-image workflow over Shert's socket. [M4 verification record](M4-VALIDATION.md#verification-record)
- The tested Docker Engine API v1.44 workflows cover version negotiation, representative lifecycle calls, and streaming through the Docker CLI, Compose, and Moby Go SDK. [Endpoint matrix](M4-VALIDATION.md#engine-api-contract)

## M4.1 FreeBSD installation and host integration

**Verified.** FreeBSD packages, host diagnostics, and boot-managed Compose passed the M4.1 gate on `amd64` and `arm64`. The installed pairs also passed M1–M4. [M4.1 verification record](M4.1-VALIDATION.md#verification-record)

1. **Package both binaries.** Produce packages for FreeBSD 15.1 `amd64` and `arm64` that install `shert` and `shert-frontend` in `/usr/local/bin`. Keep discovery of `shert-dockerfile` for existing installations. Preserve image stores, project records, and volume data across installation, upgrade, and package removal. [FreeBSD package documentation](https://docs.freebsd.org/en/books/handbook/ports/)
2. **Diagnose host readiness.** Add read-only `shert doctor` checks for frontend discovery, jail prerequisites, and store permissions. With `--network bridge`, also check forwarding, VNET, and PF anchors. Identify the missing prerequisite and the action the administrator can take for each failure.
3. **Manage prepared projects with `rc.d`.** Add the opt-in `service shert_projects` and an explicit project list in `rc.conf`. Use `shert compose -p PROJECT start` and `shert compose -p PROJECT stop` to control saved, prepared launches. Start from existing local images at boot. Stop gracefully at shutdown and retain project records and volumes. [FreeBSD rc.d guidance](https://docs.freebsd.org/en/articles/rc-scripting/)
4. **Gate on both architectures.** On fresh FreeBSD 15.1 guests, use `pkg add`, invoke `shert` and exercise frontend discovery from another directory, and check readiness diagnostics with prerequisites present and missing. Upgrade an existing M4 store and verify its images and volume data. Reboot with one project enabled and another unlisted. Verify only the enabled project starts and its data persists. Check that package removal preserves the store and that teardown restores the starting jail, mount, network, and PF inventories, including dying jails reported by `jls -d`.

## M4.2 Native build and Compose compatibility

**Verified.** The installed package, boot-managed dependency checks, and M1–M4 regressions passed on FreeBSD 15.1 `arm64` and `amd64`. [Verification record](M4.2-VALIDATION.md#verification-record)

1. **Expand the build contract.** Support local `COPY --chmod`, numeric `COPY --chown`, `SHELL`, and image `HEALTHCHECK`. Complete targeted tests of the existing `ENTRYPOINT`, `USER`, `EXPOSE`, and `LABEL` implementations. In native Compose, discover a lone `Shertfile`. Keep `Dockerfile` precedence when both files exist, and honor an explicitly selected build file first. [Dockerfile reference](https://docs.docker.com/reference/dockerfile/)
2. **Operate and monitor services.** Add native `shert compose ps` and `exec`, profile selection, and `depends_on` with `condition: service_healthy`. Use image health checks or Compose `healthcheck:` overrides. Wait for the dependency in `up` and boot-managed `start`. Report health in `ps` and propagate the workload's exit status from `exec`. [Compose service specification](https://docs.docker.com/reference/compose-file/services/)
3. **Gate on both architectures.** On FreeBSD 15.1 `amd64` and `arm64`, build and run a native stack from a `Shertfile`. Exercise file selection, delayed and failing health checks, inactive profiles, service recreation, `ps`, and `exec`. Reboot a boot-managed project and verify dependency ordering and volume persistence. Rerun M1–M4 with the matching release binaries, including the existing stock-client workflow with preloaded native images.

### FreeBSD follow-ups after M4.2

These items can proceed alongside M5 once M4.2 passes.

- **Build and Compose coverage.** Evaluate `ADD`, remote contexts, additional `COPY` options, parser directives, heredocs, build secrets and SSH mounts, additional cache and export options, and legacy `MAINTAINER`. Cover `ONBUILD`, `STOPSIGNAL`, and image-declared `VOLUME` individually. Expand Compose to includes, service scaling, and multi-network attachment.
- **FreeBSD runtime and host tooling.** Evaluate restart policies, resource accounting and limits, rootless operation, broader jail networking, and native `shert info`, `stats`, `events`, and `system` maintenance commands. Track Linux binary compatibility on FreeBSD as its own feasibility study. M6 covers native Linux hosts.
- **External client compatibility.** Evaluate registry pulls and recreation after configuration changes through the Docker API socket, engine-side builds, bidirectional TTY, and remote transport. Publish digest-pinned FreeBSD images for the compatibility catalog once the registry and release workflow are ready. Docker Desktop, Swarm, Docker plugins, and Buildx drivers require separate designs and client fixtures before scheduling.

## M5 Native macOS

**Developer preview.** Shert runs `darwin/arm64` Mach-O workloads on Apple
Silicon using the host XNU kernel and macOS system libraries. The preview
runs as the invoking user. [Installation](INSTALL-MACOS.md) · [Validation](M5-VALIDATION.md)

1. Carry the explicit image platform through the shared engine. Keep a
   separate Darwin image store and retain compatibility with the installed
   FreeBSD engine, packages, and stores.
2. Load and run a local Darwin OCI image with scoped file access and no
   direct networking. Allow fork/exec children while blocking session
   changes and `posix_spawn`. Verify cleanup for interrupted supervision
   and detached-child attempts before publishing the preview.
3. Build a native `Shertfile` with exec-form `RUN`, persist named-volume data,
   and run a local Compose service through the Shert loopback relay.

### Apple Silicon stability milestones

The stable target is developer-controlled `darwin/arm64` projects running
under the invoking user on macOS. Use Space and a separate two-service
fixture as the release workloads.

- **M5.1 Reproducible Space and host readiness.** Prepare verified native
  Node and frozen Bun dependencies from a clean checkout. Build and run
  Space in an isolated store with an inherited listener. Check HTTP, logs
  and teardown. Make `doctor` report the launcher, paired frontend and store
  readiness. The local candidate passed those checks and live `wait` from
  a long store path. [macOS follow-up verification](M5-VALIDATION.md#macos-stability-follow-up)
- **M5.2 Launcher and process ownership.** Gate a supported launcher on
  executable and file access, cross-instance boundaries, default network
  denial and complete cleanup of supported children. On macOS 27.2.1,
  distinct App Sandbox identities isolated files, but staged Mach-O execution
  was denied and descendants could leave the group `launchd` cleans up.
  M5.2 remains open until a supported launcher proves execution, ownership and
  recovery.
  [Launcher trials](M5-VALIDATION.md#supported-launcher-feasibility)
- **M5.3 Developer lifecycle and Compose.** Verified on the Apple Silicon
  developer preview with macOS 27.2.1. The packaged build passed restart,
  non-TTY attach, authorized signals, foreground Compose, `ps`, `exec -T`,
  prepared start and stop, and health-gated startup. The same build ran Space
  through its HTTP, exec, saved lifecycle, and teardown checks.
  [M5.3 validation](M5-VALIDATION.md#m53-developer-lifecycle-and-compose)
- **M5.4 Networking.** Verify loopback remapping and multiple listeners for
  `run`, `create` and Compose. Add project-scoped Unix endpoints and an
  opt-in HTTPS broker. Verify port release, project ownership and Space's
  upstream and offline paths.
- **M5.5 Darwin images and builds.** Carry the native platform through
  registry authentication, manifest selection, push/pull and build bases.
  The local registry gate passed mixed-platform selection, push and a
  digest-pinned multi-stage build. Release a reference image after the
  stable gate clears. [Registry validation](M5-VALIDATION.md#macos-stability-follow-up)
- **M5.6 Stable distribution.** Verify the signed engine, frontend and
  launcher together on physical Macs. Check a clean installation, migration
  from the preview, rollback, and data retention. Distribute the verified
  artifacts through the Homebrew tap and GitHub releases.

Evaluate interactive terminals, `posix_spawn`, job control, scoped host
bind mounts, resource controls, ordinary TCP sockets, DNS, UDP and stock
Docker clients through their own native gates. Support for untrusted images
requires a separate containment and termination contract.

## M6 Native Linux

**Planned.** Run a standard `linux/amd64` OCI image on a Linux host using `runc` for low-level isolation. Verify image selection, lifecycle, logs, exit status, and cleanup before expanding to `arm64`, rootless execution, and published ports. [runc](https://github.com/opencontainers/runc)

## M7 Native Windows

**Planned.** Run a matching Nano Server image on Windows Server 2025 `amd64` using process isolation through Microsoft's `hcsshim`. Verify native layer preparation, lifecycle, logs, exit status, and cleanup on that host and image pair. [Microsoft hcsshim](https://github.com/microsoft/hcsshim) · [Windows host and image compatibility](https://learn.microsoft.com/en-us/virtualization/windowscontainers/deploy-containers/version-compatibility)

## Native platform verification

Run each release gate on its target operating system before marking the platform verified. Record the host OS build, architecture, tested binary hashes, exact commands, exit statuses, and artifact paths. Link the evidence from the compatibility matrix. [Compatibility matrix](COMPATIBILITY.md)
