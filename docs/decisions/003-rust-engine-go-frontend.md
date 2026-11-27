# ADR-003 Rust engine and Go build frontend

## Status

Accepted for the M1 implementation. Supersedes [ADR-002](002-implementation-language.md).

## Context

Shert owns the FreeBSD jail lifecycle, image store, registry operations, and build execution. Its roadmap grows support for existing Dockerfiles in stages. Reusing BuildKit's parser gives both recipe filenames a common grammar.

## Decision

Ship a Rust `shert` executable and a Go `shert-dockerfile` helper. Rust owns input selection, filesystem access, registry transfer, image assembly, and the FreeBSD base tools. The helper uses BuildKit's parser, instruction types, and shell lexer, plus Moby's ignore matcher. Go also provides the acceptance suite and release tooling.

Use protocol version 1 over stdin and stdout. Each helper process accepts one JSON request and returns one JSON response. The `parse` operation validates the recipe and returns its base reference. `resolve` takes the recipe and inherited build environment and returns ordered instructions with source line numbers. `ignore` returns the included paths from the candidate paths supplied by the engine. Install the helper beside `shert` so the engine can resolve it from its own executable path.

M2 moves both sides to protocol version 2, because the version 1 helper ignores unknown request fields. `parse` and `resolve` also take a `build_args` map. They expand `ARG` instructions before `FROM`, and the response lists unused build arguments in `unused_build_args`.

## Alternatives considered

- A Go engine could use the BuildKit packages directly and ship a single executable.
- A Rust frontend would also allow a single production executable. Shert would own the parser parity work as Dockerfile coverage expands.

## Consequences

Package the two executables together for each target architecture. Validate the interface, BuildKit behavior, registry interoperability, and jail behavior in both FreeBSD guests before claiming M1 compatibility. Users need the packaged executables and FreeBSD's base jail tools. Building and validating the release requires both toolchains.
