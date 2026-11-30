# Shert compatibility

M1–M4 passed on FreeBSD 15.1 `amd64` and `arm64`. This matrix tracks the `shert` CLI, build files, OCI images, and Docker clients. [M1 verification record](M1-VALIDATION.md#verification-record) · [M2 verification record](M2-VALIDATION.md#verification-record) · [M4 verification record](M4-VALIDATION.md#verification-record) · [Roadmap](ROADMAP.md)

Every planned row targets FreeBSD 15.1 on both `amd64` and `arm64` unless the row specifies a narrower or deferred target. A **planned** row becomes **verified** once its gate passes on each claimed target and the matrix links to the evidence. **Platform-limited** means the feature depends on host behavior and needs its own FreeBSD contract or a platform diagnostic. Record Docker, BuildKit, and Compose reference versions alongside parity results.

The M3 core gate passed on FreeBSD 15.1 amd64 and arm64. Its scope covers the lifecycle commands, named networks and volumes, native OCI archives,
TLS registry auth, and dual-architecture indexes. Build coverage includes
multi-stage targets, local named contexts, stage caching, and bind, tmpfs, and
locked cache mounts. Rows marked **M3 core** describe implemented interfaces within that scope.
[M3 validation](M3-VALIDATION.md#verification-record)

## Apple Silicon macOS developer preview

The initial platform is `darwin/arm64` on macOS 27.2.1. The preview covers
local OCI archives, native scratch builds with exec-form `RUN`, standard
streams and exit statuses, and container lifecycle with rootless
fork/exec supervision. The Compose subset uses named volumes,
`network_mode: none`, and one loopback TCP relay per service. Workloads use
the supplied Unix listener descriptor for published traffic. The baseline
FreeBSD rows below have their own validation. [Install](INSTALL-MACOS.md) ·
[Native and FreeBSD gates](M5-VALIDATION.md)

Current source builds also verify native registry push and pull, mixed-index
Darwin selection, and a digest-pinned multi-stage build against a local
registry. The signed App Sandbox trial left the stable launcher gate open.
[macOS follow-up verification](M5-VALIDATION.md#macos-stability-follow-up)

The M5.3 preview candidate verifies `restart`, non-TTY `attach`, and
`kill` with `TERM`, `KILL`, `INT`, `HUP`, `USR1`, and `USR2`. On macOS,
`attach` forwards input for containers created with `-i`, and Ctrl-C detaches
the client. Native Compose supports foreground `up`, `ps`, `exec -T`, and
prepared `start` and `stop`. Image and Compose health checks use exec-form
native commands, and `service_healthy` waits for the dependency's current run.
[M5.3 validation](M5-VALIDATION.md#m53-developer-lifecycle-and-compose)

## FreeBSD installation and host integration

M4.1 passed the package, host integration, and regression gates on FreeBSD 15.1 `amd64` and `arm64`. Packaged builds use the adjacent `shert-frontend` and support discovery of the legacy `shert-dockerfile` helper. [M4.1 verification record](M4.1-VALIDATION.md#verification-record) · [M4.1 roadmap](ROADMAP.md#m41-freebsd-installation-and-host-integration)

| Interface | Status | Acceptance evidence |
| --- | --- | --- |
| FreeBSD `pkg` installation | Verified M4.1 | Installed both executables in `/usr/local/bin`, exercised builds and Compose from outside the checkout, and verified legacy helper discovery. Reused M4 projects and preserved stores, project records, and volumes across package removal and reinstall. |
| `shert doctor`, `shert doctor --network bridge` | Verified M4.1 | Exercised frontend discovery, jail prerequisites, store permissions, VNET, forwarding, and PF checks. Verified actionable failure output and compared store and host inventories. |
| `service shert_projects`, native `shert compose start` and `stop` | Verified M4.1 | Rebooted with two configured projects and one unlisted project. Checked configured startup order, graceful reverse shutdown, persisted data, and host inventory after teardown, including dying jails. |

## CLI

Command names establish the interface. Flag semantics, standard output, error behavior, and exit status are part of the compatibility test for each advertised command. [Docker CLI reference](https://docs.docker.com/reference/cli/docker/)

| Commands or flags | Status | Acceptance evidence |
| --- | --- | --- |
| `version`, `build -f FILE -t TAG CONTEXT` | Verified M1 | Version output identifies Shert. Explicit and default build files produce the expected tagged image. |
| `run`, `run --rm`, `inspect`, `stop`, `rm`, `logs` | Verified M1 | Run a native image, inspect runtime state, read output, propagate the command's exit status, stop gracefully, and remove associated jail resources. Verify automatic cleanup with `--rm`. |
| `pull`, `push` | Verified M1 | Pull a native OCI base, build, push to a test registry, and pull the result by digest on the matching platform. |
| `build --build-arg` and mapped `FROM` references | Verified M2 | Build the unchanged Alpine fixture and a separate argument-expanded variant. Report the native image substitution. |
| `create`, `start`, `restart`, `kill`, `ps`, `exec`, `attach`, `wait` | M3 core | Exercise lifecycle transitions, signals, detached processes, interactive I/O, listing and filtering, and error or exit propagation. |
| Runtime options such as `--name`, `-d`, `-it`, `-e`, `--env-file`, `--workdir`, `--user`, and `--entrypoint` | M3 core | Verify container identity, detached operation, terminal behavior, environment, working directory, user selection, and argument ordering. |
| `images`, `tag`, `rmi`, `save`, `load`, registry `login` and `logout` | M3 core | Verify reference listing, retagging, image removal, supported archive formats, and authenticated registry workflows. |
| `network` and `volume` commands, `--network`, `-p`, `--mount`, `-v` | M3 core | Verify network isolation, port reachability, bind and named volume behavior, and deliberate teardown with predictable data retention. |
| `build --target`, `--platform`, `--no-cache`, and supported cache and export options | M3 core | Verify selected stages, target validation, reproducible platform selection, cache behavior, and supported output formats. |
| Native `shert info`, `stats`, `events`, and `system` maintenance commands | Deferred | Define each command's scope and verify its output and cleanup behavior. The Compose and Docker clients section records the M4 API coverage for info and events. [FreeBSD follow-ups](ROADMAP.md#freebsd-follow-ups-after-m42) |

## Build files and Dockerfile language

`Shertfile` and `Dockerfile` use the same versioned grammar and execution pipeline. With a local context, `shert build` uses the file supplied with `-f`. Otherwise it looks in the context root for `Shertfile`, then `Dockerfile`. An explicit file lookup failure is an error. The ignore file beside the selected recipe, such as `Shertfile.dockerignore` or `build.Dockerfile.dockerignore`, takes precedence over the context-root `.dockerignore`. Test each filename, explicit selection, both files present, ignore precedence, and negation rules. [Dockerfile reference](https://docs.docker.com/reference/dockerfile/) · [Build context rules](https://docs.docker.com/build/concepts/context/)

The syntax gate compares parsed form and diagnostics with the pinned reference where applicable. The execution gate checks jail behavior, resulting files, and OCI image configuration. Claim execution support when the runtime gate passes.

| Syntax or input | Status | Acceptance evidence |
| --- | --- | --- |
| `FROM`, `RUN`, `COPY`, `WORKDIR`, `ENV`, `CMD` | Verified M1 | Build a single-stage recipe from a native base under both filenames. Verify local context copying, shell and JSON forms for `RUN` and `CMD`, working directory, environment, and output. |
| `ARG` before `FROM` and mapped native base resolution | Verified M2 | Expand build arguments before exact reference lookup. Exercise defaults and explicit overrides. Verify the selected native digest and platform. |
| Stage-scoped `ARG`, `FROM ... AS`, `FROM scratch`, `FROM --platform`, and `COPY --from` | M3 core | Verify argument scope, stage selection and reuse, empty bases, explicit native platforms, and copy sources from both stages and supported external images. Stage aliases and `scratch` bypass image mapping. Reject external images for an unsupported platform. |
| `ENTRYPOINT`, `USER`, `EXPOSE`, `LABEL` | Verified M4.2 | Check OCI config, effective arguments, user and group identity, TCP and UDP port metadata, and inherited labels. M3 also exercises entrypoint, user selection, and labels. [M4.2 validation](M4.2-VALIDATION.md) |
| Local `COPY --chmod`, numeric `COPY --chown`, `SHELL`, image `HEALTHCHECK` | Verified M4.2 | Check octal and symbolic modes, numeric ownership, shell inheritance, and image health configuration and behavior. [M4.2 validation](M4.2-VALIDATION.md) |
| Local named contexts, stage caching, and bind, tmpfs, and locked cache mounts | M3 core | Verify local context selection, cache hits and invalidation, and execution with each supported mount type. [M3 validation](M3-VALIDATION.md) |
| `ADD`, additional `COPY` options, and remote contexts | Deferred | Compare archive extraction, source types, checksums, and extended copy behavior with the reference. Test context confinement and remote input diagnostics. |
| `MAINTAINER`, `ONBUILD`, `STOPSIGNAL`, `VOLUME`, parser directives, and heredocs | Deferred | Verify legacy metadata, trigger timing and inheritance, stop signaling, image-declared volumes, directives, and heredoc behavior individually. |
| Build secrets, SSH mounts, additional caching and exporters | Deferred | Verify cache behavior, output formats, and absence of credentials from resulting layers. |

Versioned frontend features, Buildx commands and drivers, and BuildKit protocol behavior each require their own evidence. The Go frontend uses the BuildKit parser for the shared grammar. [FreeBSD follow-ups](ROADMAP.md#freebsd-follow-ups-after-m42) · [BuildKit](https://github.com/moby/buildkit) · [Docker Buildx](https://docs.docker.com/reference/cli/docker/buildx/)

## Linux image references and OCI interoperability

For a supported `FROM` reference, Shert expands build arguments and normalizes the image reference before checking for an exact match. A checked-in `shert-images.toml` takes precedence over built-in catalog entries. The resulting base is a digest-pinned FreeBSD image selected for the target architecture. Build output shows the substitution, and metadata records the requested reference, resolved digest, platform, and mapping revision. An unmatched Linux reference reports the supported alternatives. [Docker image references](https://docs.docker.com/reference/cli/docker/image/tag/) · [OCI image specification](https://github.com/opencontainers/image-spec)

| Feature | Status | Acceptance evidence |
| --- | --- | --- |
| Native manifests, upstream image index consumption, layer storage, and registry transfer | Verified M1 | Pull the README base tag and select the matching manifest from the upstream index on each host. Verify the published OCI config reports `freebsd` and the matching architecture. Round-trip through a registry, verify digests, and run the retrieved image in a jail. |
| Exact Alpine image substitution | Verified M2 with project mapping | Map `alpine:3.24.4` and its canonical `docker.io/library/alpine:3.24.4` spelling to the same digest-pinned FreeBSD base using `shert-images.toml`. An unrelated registry, tag, or digest without a matching rule produces a diagnostic. The built-in catalog entry has no published targets yet. [Image mapping decision](decisions/001-native-engine-and-image-mapping.md) · [FreeBSD follow-ups](ROADMAP.md#freebsd-follow-ups-after-m42) |
| Alpine package shim | Verified M2 | Reach the configured FreeBSD package source from the build jail and build the unchanged `RUN apk add --no-cache curl ca-certificates` fixture. Verify `curl` reaches and trusts the HTTPS endpoint from the runtime jail. Inspect the new layer for retained package downloads or cache indexes. Exercise unsupported options, packages, and version constraints, including a mixed supported and unsupported package list. A failed shim invocation must produce no successful layer. |
| Multi-architecture image indexes | Verified M3 | Published a single OCI index with `freebsd/amd64` and `freebsd/arm64` descriptors. Both guests pulled it into empty stores and ran the matching image. |
| Linux image layers, Linux binaries, and Linux-specific runtime settings | Platform-limited | Native execution runs on the FreeBSD kernel. Verify clear diagnostics for a Linux image with no mapping and Linux settings such as Linux capabilities or seccomp profiles. Track FreeBSD equivalents by feature and evaluate Linux binary compatibility on FreeBSD separately. [FreeBSD follow-ups](ROADMAP.md#freebsd-follow-ups-after-m42) |

The Alpine shim covers the documented invocation and package allowlist. It executes the original `RUN` line in the replacement image and uses FreeBSD packages. [Official Alpine image tags](https://github.com/docker-library/official-images/blob/master/library/alpine) · [Alpine `apk` documentation](https://docs.alpinelinux.org/user-handbook/0.1a/Working/apk.html) · [OCI Distribution Specification](https://github.com/opencontainers/distribution-spec)

## Compose and Docker clients

| Interface | Status | Acceptance evidence |
| --- | --- | --- |
| Compose file discovery and `compose config` | Verified M4 | Compared normalized JSON with Docker Compose 5.5.0 across the four default filenames, explicit and implicit local merges, project naming, env files, and interpolation. |
| Native `shert compose up`, `down`, `logs` | Verified M4 | Exercised a local build, one managed bridge per service, service aliases, named volumes, detached and foreground sessions, logs and follow, service recreation, and volume persistence. |
| Stock `docker compose up`, `down`, `logs` | Verified M4 | Exercised preloaded native images with `--no-build --pull never` in detached and foreground sessions, logs and follow, unchanged reruns, and cleanup. |
| Native Compose build-file discovery | Verified M4.2 | Discover a lone `Shertfile`, preserve `Dockerfile` precedence when both files exist, and honor an explicit build file. [M4.2 validation](M4.2-VALIDATION.md) |
| Native `shert compose ps`, `exec`, profiles, and `service_healthy` dependencies | Verified M4.2 | Report service health, propagate the exec exit code, and exclude inactive profile services. Verify image checks and Compose overrides, delayed and failing dependencies, boot-managed `start`, recreation, and volume persistence. [M4.2 validation](M4.2-VALIDATION.md) |
| Compose includes, scaling, and multi-network attachment | Deferred | Design and gate each feature against native service behavior. [FreeBSD follow-ups](ROADMAP.md#freebsd-follow-ups-after-m42) |
| Docker Engine API v1.44 subset | Verified M4 workflows | The opt-in Unix socket covers negotiation, info, lifecycle, logs, events, output-only attach, and non-TTY exec. The pinned Docker CLI, Compose plugin, and Moby SDK exercise the documented workflows. [Endpoint matrix](M4-VALIDATION.md#engine-api-contract) |
| External client registry pulls, changed-config recreation, builds, bidirectional TTY, and remote transport | Deferred | Gate each capability through the external client and API. [FreeBSD follow-ups](ROADMAP.md#freebsd-follow-ups-after-m42) |
| Docker Desktop, Swarm, Docker plugins, and Buildx drivers | Deferred | Ecosystem integrations require separate designs and client fixtures before they move onto the roadmap. |

Compose schema acceptance and service behavior have separate gates. The Docker
API scope is limited to the documented v1.44 endpoints and request options.
[M4 validation](M4-VALIDATION.md) · [Compose Specification](https://compose-spec.github.io/compose-spec/spec.html) · [Docker Engine API](https://docs.docker.com/reference/api/engine/version/v1.44/)
