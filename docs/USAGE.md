# Using Shert

These examples assume root access on the FreeBSD host and an installed
Shert package. The default store is `/var/db/shert`. To use a separate
root-owned store, pass `--root` before the subcommand. [Install Shert](INSTALL.md)

## First workload

Save this example as `Shertfile` in a new directory. `Shertfile` and
`Dockerfile` use the same build language.

```dockerfile
FROM ghcr.io/freebsd/freebsd-notoolchain:15.1
CMD ["/bin/echo", "hello from FreeBSD"]
```

Run these commands as root on FreeBSD 15.1.

```sh
shert build -t hello-shert .
shert run --rm hello-shert
```

The workload prints `hello from FreeBSD`.

## Build an existing Dockerfile

The [tested Alpine mapping](M2-VALIDATION.md) supports this recipe.

```dockerfile
FROM alpine:3.24.4
RUN apk add --no-cache curl ca-certificates
CMD ["curl", "--version"]
```

Set an exact mapping in `shert-images.toml` at the build context root before
building. Point it at a digest-pinned FreeBSD compatibility image built from
[`images/alpine-3.24.4`](../images/alpine-3.24.4/README.md), and configure
[bridge networking](INSTALL.md#bridge-networking). Shert prints the
substitution and runs the result in a FreeBSD jail. Compatibility with other
Dockerfiles depends on the mapped image and the recipe. [Native engine and image mapping](decisions/001-native-engine-and-image-mapping.md)

```sh
shert build --network bridge -f Dockerfile -t alpine-curl .
shert run --rm alpine-curl
shert run --network bridge --rm alpine-curl curl -fsS https://www.freebsd.org/
```

`--build-arg KEY=VALUE` sets an `ARG` declared before `FROM`. `KEY` alone
takes the value from the environment.

## Network access

Build and runtime jails have isolated networking by default. The host handles
image registry traffic. For jail network access, configure
[bridge networking](INSTALL.md#bridge-networking) and use `--network bridge`
on `build` or `run`. The shared bridge is `shert0` (`10.88.0.1/16`). Use
`--dns IP` to override nameservers taken from the host.

## Containers, volumes, and networks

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
[M3 validation](M3-VALIDATION.md)

## Compose

Set up [bridge networking](INSTALL.md#bridge-networking), then run these
commands from a directory with a Compose file. This example uses a service
named `web`.

```sh
shert compose config
shert compose up --build -d
shert compose ps
shert compose exec -T web /bin/sh -c 'pwd'
shert compose logs -f
shert compose down
```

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
prepared and stopped services. [M4.2 validation](M4.2-VALIDATION.md)

## Start a prepared Compose project at boot

Configure [bridge networking](INSTALL.md#bridge-networking) before preparing
the project. Run these commands as root from the project directory.

```sh
shert compose -p example up -d
sysrc shert_projects_enable=YES shert_projects_list=example
service shert_projects start
```

Set `shert_projects_list` to a space-separated list of prepared projects in
the same store. Set `shert_projects_root` to an absolute path if you prepared
them with `shert --root PATH`. The default store is `/var/db/shert`. If the
store is on a separate filesystem, configure its mount in `/etc/fstab`.
The service restarts saved containers in dependency order and stops them
gracefully at shutdown. For manual control, use `shert compose -p example
start` or `shert compose -p example stop` with the same store.

Run `service shert_projects stop` before changing the project list or store.
See the [upgrade and removal steps](INSTALL.md#upgrade-or-remove) before
replacing the package.

Measure teardown with `service shert_projects stop` on the host. Allow enough
time for all listed services in `rcshutdown_timeout` and set
`kern.init_shutdown_timeout` above that budget. [FreeBSD `rc.conf(5)`](https://man.freebsd.org/cgi/man.cgi?query=rc.conf&sektion=5)

## Docker clients

A root-owned local socket also serves a Docker Engine API v1.44 subset for
preloaded FreeBSD images. See the guest setup, covered workflows, and
verification record. [M4 validation](M4-VALIDATION.md)

## Build from source

On FreeBSD 15.1, install Rust and Go, then build both executables into the
same directory. Run these commands from the repository root.

```sh
cargo build --locked --release
go build -mod=readonly -trimpath -o target/release/shert-frontend ./cmd/shert-dockerfile
export PATH="$PWD/target/release:$PATH"
shert version
```

Shert supports public image pulls and native OCI layers in uncompressed or
gzip format. For a registry round-trip, build with the registry-qualified
tag you intend to push. Use the local guest procedure to make and validate
a package. [Package build and validation](M4.1-VALIDATION.md)

## Decisions

- [Native engine, build language, and image mapping](decisions/001-native-engine-and-image-mapping.md)
- [Rust engine and Go build frontend](decisions/003-rust-engine-go-frontend.md)
- [VNET bridge networking](decisions/004-vnet-bridge-networking.md)
- [Native M3 runtime and build](decisions/005-native-m3-runtime-and-build.md)
- [Native Compose and Docker API](decisions/006-native-compose-and-docker-api.md)
