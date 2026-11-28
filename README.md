# Shert

Shert builds OCI images and runs them in FreeBSD jails through a Docker-style `shert` CLI. Shert means *layer* in Armenian (շերտ).

## Project status

M4.2 packages passed the native build, Compose, reboot, and M1–M4 regression gates on FreeBSD 15.1 `amd64` and `arm64`. The CLI and engine are in Rust. The build and Compose frontend and release validation are in Go. [Roadmap](docs/ROADMAP.md) · [Compatibility matrix](docs/COMPATIBILITY.md) · [M4.2 verification record](docs/M4.2-VALIDATION.md#verification-record)

## Install on FreeBSD

Use the package built for your FreeBSD 15.1 architecture. Run as root.

```sh
pkg add /path/to/shert-0.1.0.pkg
shert version
shert doctor
```

The package installs `shert` and `shert-frontend` in `/usr/local/bin`. On a host configured for bridge networking, run `shert doctor --network bridge` before starting networked projects. [FreeBSD bridge prerequisites](docs/decisions/004-vnet-bridge-networking.md#host-prerequisites) · [Package build and validation](docs/M4.1-VALIDATION.md)

### Start a prepared Compose project at boot

From the project directory, run these commands as root. An administrator configures bridge networking before preparing the project.

```sh
shert compose -p example up -d
sysrc shert_projects_enable=YES shert_projects_list=example
service shert_projects start
```

Set `shert_projects_list` to a space-separated list to manage multiple prepared projects in the same store. Set `shert_projects_root` to an absolute path if you prepared them with `shert --root PATH`. The default store is `/var/db/shert`. If the store is on a separate filesystem, configure its mount in `/etc/fstab`. The service restarts saved containers in dependency order and stops them gracefully at shutdown. For manual control use `shert compose -p example start` or `shert compose -p example stop` with the same store.

Run `service shert_projects stop` before changing the list or store and before upgrading or removing the package. Use `pkg delete shert` to remove the installed executables and service. The package leaves stores, volumes, and `rc.conf` settings in place.

FreeBSD limits how long shutdown scripts can run. For projects with slow VNET jail teardown, allow enough time for all listed services in `rcshutdown_timeout` and set `kern.init_shutdown_timeout` above that budget. Measure teardown with `service shert_projects stop` on the host. [FreeBSD `rc.conf(5)`](https://man.freebsd.org/cgi/man.cgi?query=rc.conf&sektion=5)

## Build and validate the preview

On FreeBSD 15.1, install Rust and Go, then build both executables into the same directory.

```sh
cargo build --locked --release
go build -trimpath -o target/release/shert-frontend ./cmd/shert-dockerfile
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

### M3 workflows

Use `shert create` followed by `shert start` to keep a container's launch
configuration and writable rootfs between runs. Use `shert exec`, `shert
attach`, and `shert wait` to interact with it. Named volumes outlive their
containers.

```sh
shert volume create app-data
shert network create --subnet 10.242.137.0/24 app-net
shert run -d --name app --network app-net -v app-data:/data \
  -p 127.0.0.1:8080:80 app-image
```

On named networks, a DNS-compatible container name resolves to that container
from peers on the same network. Examples of publish bindings include
`8080:80/tcp`, `127.0.0.1:5353:53/udp`, and `[::1]:8080:80/tcp`.
External IPv6 publishing requires `net.inet6.ip6.forwarding=1`. Use
`network create --ipv6-subnet PREFIX/64` for outbound IPv6 when the upstream
router routes that prefix to the host.

Use `build --target STAGE` for a multi-stage build and `--build-context
NAME=DIR` for local named contexts. `--no-cache` skips stage result reuse.
`save` and `load` exchange native OCI archives. Use `login --username USER
--password-stdin REGISTRY` for an authenticated TLS registry.
[M3 validation](docs/M3-VALIDATION.md)

### Compose and Docker clients

Use the paired frontend to render a local Compose project and run its native
services. Published ports use Shert's managed network setup. The M4 gate passed
on FreeBSD 15.1 amd64 and arm64.

~~~
shert compose config
shert compose up --build -d
shert compose ps
shert compose exec -T web /bin/sh -c 'pwd'
shert compose logs -f
shert compose down
~~~

In a native Compose build, `build.dockerfile` selects the recipe explicitly.
Otherwise Shert looks for `Dockerfile`, then `Shertfile`. Both accept octal
and symbolic `COPY --chmod`, numeric `COPY --chown`, `SHELL`, and
`HEALTHCHECK`.

Enable optional services with `shert compose --profile debug up -d` or
`COMPOSE_PROFILES=debug`. Run `shert compose down` before removing a profile
whose services were prepared. Named volumes survive unless you add `-v`.

`compose ps` shows service health. A service can inherit an image's
`HEALTHCHECK` or configure `healthcheck:` in Compose. A required
`service_healthy` dependency must pass its check before the dependent starts,
including when the saved project starts at boot. Use `compose ps -a` to see
prepared and stopped services. [M4.2 validation](docs/M4.2-VALIDATION.md)

A root-owned local socket also serves a Docker Engine API v1.44 subset for
preloaded FreeBSD images. See the guest setup, covered workflows, and
verification record. [M4 validation](docs/M4-VALIDATION.md)

## Decisions

- [Native engine, build language, and image mapping](docs/decisions/001-native-engine-and-image-mapping.md)
- [Rust engine and Go build frontend](docs/decisions/003-rust-engine-go-frontend.md)
- [VNET bridge networking](docs/decisions/004-vnet-bridge-networking.md)
- [Native M3 runtime and build](docs/decisions/005-native-m3-runtime-and-build.md)
- [Native Compose and Docker API](docs/decisions/006-native-compose-and-docker-api.md)

## License

Shert is licensed under the [Apache License 2.0](LICENSE).
