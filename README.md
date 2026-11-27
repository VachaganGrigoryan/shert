# Shert

Shert builds OCI images and runs them in FreeBSD jails through a Docker-style `shert` CLI. Shert means *layer* in Armenian (շերտ).

## Project status

The M1 native preview and M2 Dockerfile compatibility gates passed on FreeBSD 15.1 `amd64` and `arm64`. The CLI and engine are in Rust. The Dockerfile frontend and release validation are in Go. [Roadmap](docs/ROADMAP.md) · [Compatibility matrix](docs/COMPATIBILITY.md) · [M2 verification record](docs/M2-VALIDATION.md#verification-record)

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

The first Dockerfile compatibility release (M2) uses this unchanged Alpine recipe as a test case.

```dockerfile
FROM alpine:3.24.4
RUN apk add --no-cache curl ca-certificates
CMD ["curl", "--version"]
```

```sh
shert build --network bridge -f Dockerfile -t alpine-curl .
shert run --rm alpine-curl
shert run --network bridge --rm alpine-curl curl -fsS https://www.freebsd.org/
```

Shert resolves the exact Alpine reference to a digest-pinned FreeBSD image that supplies the tested `apk` commands, and prints the substitution. The resulting container runs in a FreeBSD jail. The built-in catalog has no published targets yet. Until it does, map the reference in `shert-images.toml` at the build context root to a compatibility image built from [`images/alpine-3.24.4`](images/alpine-3.24.4/README.md). Compatibility with other Linux-based Dockerfiles depends on the mapped image and the behavior required by the recipe. [Native engine and image mapping](docs/decisions/001-native-engine-and-image-mapping.md)

`--build-arg KEY=VALUE` sets an `ARG` declared before `FROM`. `KEY` alone takes the value from the environment.

### Network access

Jails have no network by default. `--network bridge` on `build` or `run` gives the jail a VNET interface on bridge `shert0` (`10.88.0.1/16`) behind pf NAT. `--dns IP` overrides the nameservers copied from the host's `/etc/resolv.conf`. The host needs these settings, which Shert checks but never writes:

```sh
kldload -n if_bridge if_epair pf      # or kld_list in /etc/rc.conf
sysctl net.inet.ip.forwarding=1       # or gateway_enable="YES"
```

Add these lines to `/etc/pf.conf`, then enable pf with `pfctl -e -f /etc/pf.conf` (or `pf_enable="YES"`):

```
nat-anchor "shert/*"
anchor "shert/*"
```

[VNET bridge networking](docs/decisions/004-vnet-bridge-networking.md)

## Decisions

- [Native engine, build language, and image mapping](docs/decisions/001-native-engine-and-image-mapping.md)
- [Rust engine and Go build frontend](docs/decisions/003-rust-engine-go-frontend.md)
- [VNET bridge networking](docs/decisions/004-vnet-bridge-networking.md)

## License

Shert is licensed under the [Apache License 2.0](LICENSE).
