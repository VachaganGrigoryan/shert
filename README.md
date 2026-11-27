# Shert

Shert is a planned container engine for FreeBSD. It will build OCI images and run them in FreeBSD jails through a Docker-style `shert` CLI. Shert means *layer* in Armenian (շերտ).

## Project status

Shert is at the documentation stage. The first implementation milestone targets FreeBSD 15.1 on `amd64` and `arm64`, with Go for the CLI and native engine. The [roadmap](docs/ROADMAP.md) describes what FreeBSD provides today and what Shert will build. The [compatibility matrix](docs/COMPATIBILITY.md) tracks commands, files, and features by milestone.

## Planned workflows

`Shertfile` and `Dockerfile` use the same Dockerfile language. The choice of base image and the instructions it can execute determine whether a build works on FreeBSD.

### Build from a Shertfile

Save this planned example as `Shertfile` in a build context.

```dockerfile
FROM ghcr.io/freebsd/freebsd-notoolchain:15.1
CMD ["/bin/echo", "hello from FreeBSD"]
```

The native preview will support this workflow.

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
- [Go for the CLI and engine](docs/decisions/002-implementation-language.md)
