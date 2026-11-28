# Shert compatibility

The M1 native preview and M2 Dockerfile compatibility gates passed on both target architectures. This matrix tracks the `shert` CLI, build files, OCI images, and Docker clients. [M1 verification record](M1-VALIDATION.md#verification-record) · [M2 verification record](M2-VALIDATION.md#verification-record) · [Roadmap](ROADMAP.md) · [Native engine and image mapping decision](decisions/001-native-engine-and-image-mapping.md)

Every planned row targets FreeBSD 15.1 on both `amd64` and `arm64` unless the row specifies a narrower or deferred target. A **planned** row becomes **verified** once its gate passes on each claimed target and the matrix links to the evidence. **Platform-limited** means the feature depends on host behavior and needs its own FreeBSD contract or a platform diagnostic. Record Docker, BuildKit, and Compose reference versions alongside parity results.

The M3 core gate passed on FreeBSD 15.1 amd64 and arm64. Its scope covers the lifecycle commands, named networks and volumes, native OCI archives,
TLS registry auth, and dual-architecture indexes. Build coverage includes
multi-stage targets, local named contexts, stage caching, and bind, tmpfs, and
locked cache mounts. Rows marked **M3 core** describe implemented interfaces within that scope. Other planned M3 rows track follow-up coverage.
[M3 validation](M3-VALIDATION.md#verification-record)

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
| `info`, `stats`, `events`, and `system` maintenance commands | Planned M3 evaluation | Document each command's observable scope and verify its output and cleanup behavior before advertising it. |

## Build files and Dockerfile language

`Shertfile` and `Dockerfile` use the same versioned grammar and execution pipeline. With a local context, `shert build` uses the file supplied with `-f`. Otherwise it looks in the context root for `Shertfile`, then `Dockerfile`. An explicit file lookup failure is an error. The ignore file beside the selected recipe, such as `Shertfile.dockerignore` or `build.Dockerfile.dockerignore`, takes precedence over the context-root `.dockerignore`. Test each filename, explicit selection, both files present, ignore precedence, and negation rules. [Dockerfile reference](https://docs.docker.com/reference/dockerfile/) · [Build context rules](https://docs.docker.com/build/concepts/context/)

The syntax gate compares parsed form and diagnostics with the pinned reference where applicable. The execution gate checks jail behavior, resulting files, and OCI image configuration. Claim execution support when the runtime gate passes.

| Syntax or input | Status | Acceptance evidence |
| --- | --- | --- |
| `FROM`, `RUN`, `COPY`, `WORKDIR`, `ENV`, `CMD` | Verified M1 | Build a single-stage recipe from a native base under both filenames. Verify local context copying, shell and JSON forms for `RUN` and `CMD`, working directory, environment, and output. |
| `ARG` before `FROM` and mapped native base resolution | Verified M2 | Expand build arguments before exact reference lookup. Exercise defaults and explicit overrides. Verify the selected native digest and platform. |
| Stage-scoped `ARG`, `FROM ... AS`, `FROM scratch`, `FROM --platform`, and `COPY --from` | M3 core | Verify argument scope, stage selection and reuse, empty bases, explicit native platforms, and copy sources from both stages and supported external images. Stage aliases and `scratch` bypass image mapping. Reject external images for an unsupported platform. |
| `ADD`, `COPY` options, and non-local contexts | Planned M3 | Compare supported archive extraction, source types, checksums, ownership, and modes with the reference. Test context confinement and unsupported remote input diagnostics. |
| `ENTRYPOINT`, `USER`, `EXPOSE`, `LABEL`, legacy `MAINTAINER`, `SHELL` | Planned M3 | Check image config and effective arguments, user and group identity, port metadata, inherited labels, and shell behavior. |
| `ONBUILD`, `STOPSIGNAL`, `HEALTHCHECK`, `VOLUME` | Planned M3 | Verify trigger timing and inheritance, stop signaling, health transitions, and runtime volume creation. |
| `# syntax`, `# escape`, `# check`, and heredocs | Planned M3 | Gate directive values and syntax versions individually. Compare line handling, diagnostics and heredoc behavior with the pinned reference. |
| BuildKit mounts, cache, secrets, SSH, and exporters | Planned M3 | Gate supported `RUN --mount` types and export options individually. Verify cache hits and invalidation, expected output formats, and absence of credentials from resulting layers. |

Versioned frontend features, Buildx commands and drivers, and BuildKit protocol behavior each require their own evidence. The Go frontend uses the BuildKit parser for the shared grammar. [BuildKit](https://github.com/moby/buildkit) · [Docker Buildx](https://docs.docker.com/reference/cli/docker/buildx/)

## Linux image references and OCI interoperability

For a supported `FROM` reference, Shert expands build arguments and normalizes the image reference before checking for an exact match. A checked-in `shert-images.toml` takes precedence over built-in catalog entries. The resulting base is a digest-pinned FreeBSD image selected for the target architecture. Build output shows the substitution, and metadata records the requested reference, resolved digest, platform, and mapping revision. An unmatched Linux reference reports the supported alternatives. [Docker image references](https://docs.docker.com/reference/cli/docker/image/tag/) · [OCI image specification](https://github.com/opencontainers/image-spec)

| Feature | Status | Acceptance evidence |
| --- | --- | --- |
| Native manifests, upstream image index consumption, layer storage, and registry transfer | Verified M1 | Pull the README base tag and select the matching manifest from the upstream index on each host. Verify the published OCI config reports `freebsd` and the matching architecture. Round-trip through a registry, verify digests, and run the retrieved image in a jail. |
| Exact Alpine image substitution | Verified M2 | Map `alpine:3.24.4` and its canonical `docker.io/library/alpine:3.24.4` spelling to the same FreeBSD base. Exercise the project override and show that an unrelated registry, tag, or digest without a matching rule produces a diagnostic. |
| Alpine package shim | Verified M2 | Reach the configured FreeBSD package source from the build jail and build the unchanged `RUN apk add --no-cache curl ca-certificates` fixture. Verify `curl` reaches and trusts the HTTPS endpoint from the runtime jail. Inspect the new layer for retained package downloads or cache indexes. Exercise unsupported options, packages, and version constraints, including a mixed supported and unsupported package list. A failed shim invocation must produce no successful layer. |
| Multi-architecture image indexes | Verified M3 | Published a single OCI index with `freebsd/amd64` and `freebsd/arm64` descriptors. Both guests pulled it into empty stores and ran the matching image. |
| Linux image layers, Linux binaries, and Linux-specific runtime settings | Platform-limited | Native execution runs on the FreeBSD kernel. Verify clear diagnostics for a Linux image with no mapping and inherently Linux settings such as Linux capabilities or seccomp profiles. Track any proposed FreeBSD equivalents by feature. |

The Alpine shim covers the documented invocation and package allowlist. It executes the original `RUN` line in the replacement image and uses FreeBSD packages. [Official Alpine image tags](https://github.com/docker-library/official-images/blob/master/library/alpine) · [Alpine `apk` documentation](https://docs.alpinelinux.org/user-handbook/0.1a/Working/apk.html) · [OCI Distribution Specification](https://github.com/opencontainers/distribution-spec)

## Compose and Docker clients

| Interface | Status | Acceptance evidence |
| --- | --- | --- |
| Compose file discovery and `compose config` | Planned M4 | Verify `compose.yaml`, `compose.yml`, `docker-compose.yaml`, `docker-compose.yml`, explicit `-f`, and env interpolation. Compare normalized output with a pinned `docker compose config`. |
| `compose up`, `down`, `logs` | Planned M4 | Run a two-service fixture with image or build inputs, a network, and a named volume. Verify service reachability, logs, teardown, and volume persistence. |
| Compose extensions and further commands | Planned M4 evaluation | Track profiles, multiple file merges, `include`, dependency and health behavior, secrets, and commands such as `ps` and `exec` individually. |
| Versioned Docker Engine API | Planned M4 | Publish the verified API version and covered endpoints. Test version negotiation, error bodies, logs, and attach or exec streams with an unmodified Docker CLI and an SDK client. |
| Docker Desktop, Swarm, Docker plugins, and Buildx drivers | Deferred | Ecosystem integrations require separate designs and client fixtures before they move onto the roadmap. |

Compose schema acceptance and service behavior have separate gates. Apply the same distinction to Docker Engine API request compatibility and the behavior of the underlying Shert operation. [Compose Specification](https://compose-spec.github.io/compose-spec/spec.html) · [Docker Engine API](https://docs.docker.com/reference/api/engine/)
