# ADR-004 VNET bridge networking

## Status

Accepted on 2026-11-27 for M2. Guest validation is pending.

## Context

M1 build and runtime jails have no network stack (`ip4=disable ip6=disable`). The M2 Alpine fixture needs network access in two places. The build jail runs `pkg` against the FreeBSD package source, and the runtime jail runs `curl` against an HTTPS endpoint. Both need DNS. The FreeBSD 15.1 base images ship only the `/usr/sbin/pkg` bootstrap stub, so the compatibility image also needs network access to bootstrap `pkg`. [FreeBSD jail(8)](https://man.freebsd.org/cgi/man.cgi?query=jail&sektion=8) · [FreeBSD Handbook: VNET jails](https://docs.freebsd.org/en/books/handbook/jails/#creating-vnet-jail)

## Decision

### Opt-in mode

- `shert build` and `shert run` accept `--network none|bridge`, using Docker's names. The default is `none`, which keeps the M1 behavior.
- `--network bridge` creates a VNET jail with its own network stack. Each instance gets an `epair`. The host side joins bridge `shert0`, and the jail side moves into the jail through `vnet.interface`.
- `shert0` has address `10.88.0.1/16` and is shared by all instances. Shert creates it on first use and reuses it after that. Each instance reserves the lowest free address from `10.88.0.2` to `10.88.255.254` under the store's registration lock.
- Shert loads `nat on <egress> inet from 10.88.0.0/16 to any -> (<egress>)` into the pf anchor `shert/nat`. The egress interface is the interface of the IPv4 default route.
- The host configures the jail side with `ifconfig -j <jail>` and `route -j <jail>`. It assigns the address, brings up `lo0`, and adds the default route via `10.88.0.1`. No image binary runs as root for network setup, so minimal images work.

### Host prerequisites

Shert checks these before it creates any network resource and reports the missing one. It never edits `/etc/pf.conf` or `/etc/rc.conf`.

- A kernel with VIMAGE (`kern.features.vimage=1`).
- The `if_bridge`, `if_epair`, and `pf` modules. Shert runs `kldload -n` for them.
- `net.inet.ip.forwarding=1`.
- pf enabled, with the main ruleset containing `nat-anchor "shert/*"`. Hosts that filter traffic also need `anchor "shert/*"` or their own pass rules for `shert0`.

### Ownership and recovery

- The host side of each epair has the description `shert:<instance token>`. Shert records the epair name and the reserved address in the instance journal before it attaches the interface.
- Teardown destroys an epair only when its description still matches the token. Recovery treats an epair journaled as pending, before its name was known, the same way. Unrelated interfaces are left alone.
- `shert0` and the `shert/nat` anchor are shared and stay in place after the last instance exits.

### DNS

- Before each `RUN` or container start, Shert writes `/etc/resolv.conf` into the jail root. The file lists `--dns` addresses when they are given. Otherwise it lists the host's non-loopback IPv4 nameservers. A host with only a loopback resolver fails with an error that points to `--dns`.
- The original file is saved to the private instance directory and journaled. Shert opens the file without following symlinks, and the restore also refuses to follow them.
- Cleanup restores the original file, or removes the injected one, and resets the `/etc` modification time. The build path also restores it before the layer diff, so the injected file never reaches an image layer.

## Alternatives considered

- **`ip4=inherit`.** The jail shares the host's addresses and routes without NAT or a bridge. It gives build and runtime workloads the host's network identity, and they can bind host addresses.
- **`ip4.addr` aliases on a host interface.** This avoids VNET, but the jail shares the host's network stack. Each instance needs an alias on a real interface, and isolation between instances depends on host firewall rules.

## Consequences

`--network bridge` changes host network state. It loads kernel modules, creates `shert0`, and loads a pf anchor. It needs an administrator to enable pf and add the anchor reference once. Instances on `shert0` can reach each other. Each instance has its own address and is reachable only through NAT. M2 supports IPv4 only. Published ports, user-defined networks, and IPv6 are deferred to M3.
