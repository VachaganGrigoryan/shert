# Install Shert on FreeBSD

Shert releases provide packages for FreeBSD 15.1 on amd64 and arm64. Run
the commands in a Bourne-compatible shell as root on the host, outside
any jail. [Release downloads](https://github.com/VachaganGrigoryan/shert/releases)

## Check the host

```sh
freebsd-version -u
uname -m
```

Use FreeBSD 15.1-RELEASE, including its patch releases. Bootstrap the
FreeBSD package manager if `pkg -N` reports it is unavailable.

```sh
pkg -N || pkg bootstrap
pkg config ABI
```

| `pkg config ABI` | Release asset for v0.1.0 |
| --- | --- |
| `FreeBSD:15:amd64` | `shert-0.1.0-freebsd-15.1-amd64.pkg` |
| `FreeBSD:15:aarch64` | `shert-0.1.0-freebsd-15.1-arm64.pkg` |

FreeBSD reports `arm64` from `uname -m` on a 64-bit Arm host and uses
`aarch64` in the package ABI.
[FreeBSD Handbook](https://docs.freebsd.org/en/books/handbook/ports/#pkgng-initial-setup)

## Download, verify, and install

From a new download directory, run the block below for v0.1.0. For a later
release, set `version` to the version listed on GitHub. The block verifies
the checksum for the selected package before installing it.

```sh
(
    set -eu
    version=0.1.0
    case "$(freebsd-version -u)" in
        15.1-RELEASE*) ;;
        *) echo 'Shert requires FreeBSD 15.1-RELEASE.' >&2; exit 1 ;;
    esac
    case "$(pkg config ABI)" in
        FreeBSD:15:amd64) arch=amd64 ;;
        FreeBSD:15:aarch64) arch=arm64 ;;
        *) echo 'Unsupported FreeBSD package ABI.' >&2; exit 1 ;;
    esac
    asset="shert-${version}-freebsd-15.1-${arch}.pkg"
    release="https://github.com/VachaganGrigoryan/shert/releases/download/v${version}"

    fetch -o "$asset" "$release/$asset"
    fetch -o SHA256SUMS "$release/SHA256SUMS"
    expected=$(awk -v asset="$asset" '
        $2 == asset { count++; digest = $1 }
        END { if (count == 1) print digest; else exit 1 }
    ' SHA256SUMS)
    if [ "$(sha256 -q "$asset")" != "$expected" ]; then
        echo "SHA-256 checksum mismatch for $asset" >&2
        exit 1
    fi
    pkg add "./$asset"
)
```

The package installs `shert` and its matching frontend in
`/usr/local/bin`, and registers the disabled-by-default
`shert_projects` service. Check the installation.

```sh
pkg info -l shert
/usr/local/bin/shert version
/usr/local/bin/shert doctor
```

If the full path works but `shert` cannot be found, put `/usr/local/bin`
on your shell's `PATH`. Follow any failed `doctor` checks before
starting a workload. A successful check includes the paired frontend,
jail inventory and devfs ruleset 4.
[Run a first workload](USAGE.md#first-workload)

## Bridge networking

The first workload runs in an isolated jail and needs only host
connectivity to pull its base image. Configure VNET bridge networking to
give jails network access or run a native Compose project.

Load the bridge and epair cloners and enable IPv4 forwarding.

```sh
kldload -n if_bridge if_epair pf
sysctl net.inet.ip.forwarding=1
```

Preserve the existing PF configuration. Add the translation anchor in
the translation section and the filter anchor in the filtering section
of `/etc/pf.conf`.

```pf
nat-anchor "shert/*"
anchor "shert/*"
```

Validate with `pfctl -nf /etc/pf.conf`. Apply the validated rules with
`pfctl -f /etc/pf.conf` and enable PF with `pfctl -e` if it is disabled.
For persistent configuration, add `if_bridge` and `if_epair` to your
existing `kld_list`, and set `gateway_enable="YES"` and
`pf_enable="YES"` in `/etc/rc.conf`.

```sh
shert doctor --network bridge
```

[Bridge prerequisites](decisions/004-vnet-bridge-networking.md#host-prerequisites) ·
[Start a prepared Compose project at boot](USAGE.md#start-a-prepared-compose-project-at-boot)

## Upgrade or remove

If you use the boot service, run `service shert_projects stop` first.
Stop other active projects with `shert compose -p PROJECT stop` and
standalone containers with `shert stop NAME`, using the same store
with which they were created.

For an upgrade, repeat [Download, verify, and install](#download-verify-and-install)
with the newer version. For a same-version reinstall, use
`pkg add -f ./PACKAGE.pkg` after verifying the asset checksum. Run
`shert version` and `shert doctor` before restarting your workloads.

```sh
pkg delete shert
```

Package removal leaves stores, volumes, and `/etc/rc.conf` entries in place.
The default store is `/var/db/shert`. If you no longer use boot-managed
projects, remove the `shert_projects_enable`, `shert_projects_list`, and
`shert_projects_root` settings from your configuration.

## Install from source

Build the matching engine and frontend and follow the native packaging
procedure to produce a local `.pkg`. [Build from source](USAGE.md#build-from-source) ·
[FreeBSD packaging procedure](M4.1-VALIDATION.md)
