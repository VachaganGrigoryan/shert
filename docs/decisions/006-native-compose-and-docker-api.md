# ADR-006 Native Compose and Docker API

## Status

Accepted for M4 implementation. See the validation record for support by platform.

## Context

Native Compose needs a spec-compatible project model and repeatable creation of
Shert jails, networks, and volumes. The ported Docker CLI and Compose plugin
also need the wire responses and streams of a Docker Engine endpoint.

## Decision

- The paired Go frontend loads and normalizes local Compose projects with the
  same compose-go release as the pinned Compose client. Rust owns native builds,
  project reconciliation, and store mutations. Native project ownership lives
  in Shert records and is independent of Docker Compose discovery labels.
- Shert serves a Docker API v1.44 subset over an opt-in, root-owned Unix socket.
  Both client paths use the same jail runtime, named networks, and volume store.
  The service reports FreeBSD as its operating system.
- The runtime records logs and lifecycle events in the store so a service
  supervisor can outlive clients and the socket server. Foreground Compose
  needs a subscription before start. Engine attach and exec use HTTP upgrades,
  and event subscriptions track lifecycle transitions independently.
- Compose services use one managed bridge attachment each. The network owns
  service alias resolution. Subnet selection coordinates with existing Shert
  networks and host routes.

## Alternatives considered

FreeBSD ports provide the Docker client and Compose plugin. Dockerbox runs the
Docker daemon in a Debian bhyve guest. Podman provides a FreeBSD-native API
service backed by its own runtime and store. Shert can use these projects as
references and reuse the client and loader while serving its own jail records.
[FreeBSD ports](https://cgit.freebsd.org/ports/tree/sysutils/docker-compose/Makefile) · [Dockerbox report](https://www.freebsd.org/status/report-2026-07-2026-09/dockerbox/) · [Podman service](https://docs.freebsd.org/en/books/handbook/containers/#_daemonising_podman)

## Consequences

Native Compose uses the paired frontend. Docker clients connect to a trusted
local socket and use preloaded FreeBSD images. The version number identifies
the tested wire contract. The compatibility matrix lists its endpoint scope.
