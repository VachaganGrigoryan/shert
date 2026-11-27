# ADR-001 Native engine and image mapping

## Status

Accepted on 2026-11-27. Implementation is planned.

## Context

FreeBSD provides jails and official FreeBSD OCI images. Docker users expect familiar commands and build files, and many existing Dockerfiles name Linux base images and invoke tools from their distributions. Reusing the file language addresses parsing. Reusing a recipe also requires a FreeBSD image that can execute its commands. [FreeBSD Handbook](https://docs.freebsd.org/en/books/handbook/containers/) · [Dockerfile reference](https://docs.docker.com/reference/dockerfile/)

## Decision

### Engine and build files

- Shert owns the CLI, jail lifecycle, image storage, build execution, networking, and volumes. The Go engine starts with a narrow adapter around FreeBSD's base jail tools. Podman, Buildah, and `ocijail` serve as behavior and interoperability references. [FreeBSD jail tools](https://man.freebsd.org/cgi/man.cgi?query=jail&sektion=8) · [OCI FreeBSD runtime configuration](https://github.com/opencontainers/runtime-spec/blob/v1.3.0/config-freebsd.md)
- One versioned Dockerfile language and build pipeline accepts `Shertfile` and `Dockerfile`. Select the explicit `-f` file when present. Otherwise select `Shertfile` if it exists, then `Dockerfile` in the build context. The selected file's adjacent `<filename>.dockerignore` takes precedence over the build-context root `.dockerignore`. [Docker build contexts](https://docs.docker.com/build/concepts/context/)

### Base-image substitution

- Expand supported build arguments and resolve `scratch` and named build stages first. Normalize external `FROM` references using Docker naming rules. For example, `alpine:3.24.4` and `docker.io/library/alpine:3.24.4` identify the same rule. Match the full normalized reference. Other registries, tags, and digest-qualified references need their own rules. [Docker image references](https://docs.docker.com/reference/cli/docker/image/tag/)
- Look up exact rules in the project-root `shert-images.toml` before the built-in versioned catalog. A rule selects a digest-pinned FreeBSD image for the requested FreeBSD architecture. If neither catalog has an exact rule, resolve an image with a matching native platform directly. Give an actionable error for an unmapped Linux base or a mapping that lacks a compatible FreeBSD target. Validate the jail userland against the supported host release. [FreeBSD jail host configuration](https://docs.freebsd.org/en/books/handbook/jails/#jails-host-configuration)
- Show each substitution in build output. Record the requested reference, resolved FreeBSD image and digest, target platform, and catalog revision or project file digest in build metadata. OCI base-image annotations describe the actual FreeBSD parent. Use Shert metadata for the requested Linux reference. [OCI image annotations](https://github.com/opencontainers/image-spec/blob/v1.1.1/annotations.md)

### First Alpine mapping

- The first rule covers `docker.io/library/alpine:3.24.4`. Publish a matching FreeBSD compatibility image for each target architecture before enabling the rule. The target supplies `/bin/sh`, a working FreeBSD package manager, and an `apk` shim. [Official Alpine image definition](https://github.com/docker-library/official-images/blob/master/library/alpine)
- The first shim accepts `apk add --no-cache` with one or both allowlisted package names. It maps `curl` to the FreeBSD `curl` package and `ca-certificates` to `ca_root_nss`. Verify the installed tools and certificate behavior on the chosen image. Validate all arguments before running the package manager. An unsupported package, flag, or version constraint fails the command and the build commits no layer for that instruction. [Alpine package manager](https://docs.alpinelinux.org/user-handbook/0.1a/Working/apk.html) · [FreeBSD curl port](https://github.com/freebsd/freebsd-ports/blob/main/ftp/curl/Makefile) · [FreeBSD CA roots port](https://cgit.freebsd.org/ports/tree/security/ca_root_nss)
- Use temporary download and repository caches for the shim invocation. Verify the committed layer has no package downloads or cache indexes from that invocation. [Alpine `apk` reference](https://github.com/alpinelinux/apk-tools/blob/master/doc/apk.8.scd) · [FreeBSD `pkg install`](https://man.freebsd.org/cgi/man.cgi?query=pkg-install)

## Alternatives considered

- **Wrap an existing engine.** Podman and Buildah already provide native OCI workflows. A wrapper would accelerate a prototype and leave lifecycle, storage, and build behavior owned by the wrapped engine.
- **Require each recipe to switch to a FreeBSD base manually.** This keeps image resolution simple and requires editing recipes that Shert could handle through a tested mapping.
- **Run Linux images with a Linux kernel.** A Linux VM would address a different workload requirement and add a second execution environment. Shert's selected target is FreeBSD-native workloads.

## Consequences

Compatibility depends on the exact base-image reference, target architecture, and commands needed by the recipe. Each mapping needs a published FreeBSD image, reproducible fixtures, and maintenance as upstream images change. The [compatibility matrix](../COMPATIBILITY.md) records which build and runtime behaviors each milestone is expected to verify.
