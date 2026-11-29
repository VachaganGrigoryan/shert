<img src="docs/assets/shert.svg" alt="Shert logo" width="96" height="96">

# Shert

Shert builds OCI images and runs them in FreeBSD jails with a Docker-style
CLI. The name means *layer* in Armenian (շերտ).

**Verified on FreeBSD 15.1 for amd64 and arm64.** See the
[package and reboot verification record](docs/M4.2-VALIDATION.md#verification-record).

[Download packages](https://github.com/VachaganGrigoryan/shert/releases) ·
[Install on FreeBSD](docs/INSTALL.md) ·
[Apple Silicon preview](docs/INSTALL-MACOS.md) ·
[GitHub Wiki](https://github.com/VachaganGrigoryan/shert/wiki)

## Run a first workload

Save this as `Shertfile` in a new directory on your FreeBSD host.

```dockerfile
FROM ghcr.io/freebsd/freebsd-notoolchain:15.1
CMD ["/bin/echo", "hello from FreeBSD"]
```

Run these commands as root from that directory. The host pulls the base
image, and the workload runs in an isolated jail.

```sh
shert build -t hello-shert .
shert run --rm hello-shert
```

The workload prints `hello from FreeBSD`.

[Usage guide](docs/USAGE.md) · [Compatibility](docs/COMPATIBILITY.md) ·
[Roadmap](docs/ROADMAP.md) · [Apache 2.0 license](LICENSE)
