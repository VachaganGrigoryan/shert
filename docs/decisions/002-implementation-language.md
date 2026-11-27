# ADR-002 Go for the CLI and engine

## Status

Accepted on 2026-11-27. Library versions will be selected in the native preview after testing on FreeBSD.

## Context

Shert needs a CLI and a native engine on FreeBSD `amd64` and `arm64`. It also needs Dockerfile parsing, OCI registry access, and a way to interact with FreeBSD jail tools. The choice should minimize duplicated Dockerfile semantics and keep privileged host integration easy to test.

## Decision

Use Go for the `shert` CLI and engine. Evaluate and pin upstream BuildKit parser and instruction packages for the shared `Shertfile` and `Dockerfile` input. Evaluate `go-containerregistry` for OCI manifest selection and registry transfer. Shert owns build execution, image storage, and jail lifecycle. Keep calls to FreeBSD base tools in a narrow platform package. [Go FreeBSD releases](https://go.dev/dl/) · [BuildKit parser](https://pkg.go.dev/github.com/moby/buildkit/frontend/dockerfile/parser) · [BuildKit instructions](https://pkg.go.dev/github.com/moby/buildkit/frontend/dockerfile/instructions) · [Go OCI registry library](https://pkg.go.dev/github.com/google/go-containerregistry/pkg/v1/remote)

## Alternatives considered

| Language | Fit for Shert |
| --- | --- |
| Rust | Offers memory-safe systems programming and supported native toolchains on both target architectures. A Rust Dockerfile parser would need a dedicated parity suite against BuildKit. [Rust FreeBSD targets](https://doc.rust-lang.org/rustc/platform-support/freebsd.html) · [Rust Dockerfile parser](https://github.com/taiki-e/parse-dockerfile) |
| C | Provides direct access to native jail APIs. The broader engine would require more Dockerfile and registry integration work and manual memory management. [FreeBSD jail system calls](https://man.freebsd.org/cgi/man.cgi?query=jail_set&sektion=2) |

## Consequences

Go provides the most direct route to using the upstream Dockerfile parser in-process. Parser reuse covers part of the file compatibility work. Build execution and runtime behavior need their own fixtures. Before pinning the parser or OCI libraries, run the Go tests and targeted parser and registry fixtures on FreeBSD 15.1 `amd64` and `arm64`. See the [native preview gate](../ROADMAP.md#m1-native-engine-preview).
