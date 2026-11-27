# Shert

Shert builds OCI images and runs them in FreeBSD jails through a Docker-style `shert` CLI. Shert means *layer* in Armenian (շերտ).

## Project status

The M1 native preview passed acceptance on FreeBSD 15.1 `amd64` and `arm64`. The CLI and engine are in Rust. The Dockerfile frontend and release validation are in Go. The [roadmap](docs/ROADMAP.md) describes upcoming milestones. The [compatibility matrix](docs/COMPATIBILITY.md) tracks verified commands, files, and features.

## Build and validate the preview

On FreeBSD 15.1, install Rust and Go, then build both executables into the same directory.

```sh
cargo build --locked --release
go build -trimpath -o target/release/shert-dockerfile ./cmd/shert-dockerfile
export PATH="$PWD/target/release:$PATH"
shert version
```

The engine commands require root. Set `--root` to use a separate root-owned store. The default is `/var/db/shert`. M1 runs local, trusted build recipes and FreeBSD workloads in offline jails. The FreeBSD host handles registry traffic. Use the local guest procedure to validate a release. [M1 validation](docs/M1-VALIDATION.md)

M1 supports public image pulls and native OCI layers in uncompressed or gzip format. For a registry round-trip, build with the registry-qualified tag you intend to push.

## Workflows

`Shertfile` and `Dockerfile` use the same Dockerfile language. The choice of base image and the instructions it can execute determine whether a build works on FreeBSD.

### Build from a Shertfile

Save this example as `Shertfile` in a build context.

```dockerfile
FROM ghcr.io/freebsd/freebsd-notoolchain:15.1
CMD ["/bin/echo", "hello from FreeBSD"]
```

Run these commands as root on FreeBSD 15.1.

```sh
shert build -t hello-shert .
shert run --rm hello-shert
```

### Build an existing Dockerfile

The first Dockerfile compatibility release will use this unchanged Alpine recipe as a test case.

```dockerfile
FROM alpine:3.24.4
RUN apk add --no-cache curl ca-certificates
CMD ["curl", "--version"]
```

```sh
shert build -f Dockerfile -t alpine-curl .
shert run --rm alpine-curl
```

Shert will resolve the exact Alpine reference to a FreeBSD image that supplies the tested `apk` commands. The resulting container runs in a FreeBSD jail. Compatibility with other Linux-based Dockerfiles will depend on the mapped image and the behavior required by the recipe. [Native engine and image mapping](docs/decisions/001-native-engine-and-image-mapping.md)

## Decisions

- [Native engine, build language, and image mapping](docs/decisions/001-native-engine-and-image-mapping.md)
- [Rust engine and Go build frontend](docs/decisions/003-rust-engine-go-frontend.md)
