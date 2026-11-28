# ADR-005 Native M3 runtime and build

## Status

Accepted for M3 implementation. See the validation record for support by platform.

## Context

M3 adds Docker-style process control, persistent mounts, published ports, and artifact exchange. These features need durable Shert state even when the underlying work is performed by FreeBSD.

## Decision

- The runtime owns each jail's launch specification, resources, and exit status. A per-container supervisor owns process handles and terminal I/O. A separate launcher enters the jail before applying credentials and the workload environment. It can launch a static binary from a scratch image.
- Host-side nullfs supplies bind and named volume mounts. The resource journal tracks ownership through startup and recovery. A volume has a separate lifetime and stays allocated until explicit removal.
- Each named network has a VNET bridge and a local-unbound instance. A host-wide journal coordinates address and port allocation across stores. The built-in bridge retains its existing IPv4 address space. New bridge instances with port mappings and named networks also use IPv6.
- PF redirects external IPv4 and IPv6 TCP and UDP and preserves the peer IP. Host-originated connections use native bound sockets because ingress redirection alone cannot cover loopback. The relay may change the client address. Shert makes concrete bindings against the host address inventory observed at start. Restart after changing the host's addresses. Administrators supply the IPv6 route for a network created with a routed prefix.
- The paired frontend uses protocol v3 for stage discovery and stage-local instruction expansion. Shert builds the selected dependency graph with private root filesystems and stores completed results by content. The local result cache applies to stages with confined immutable inputs. The RUN cache mount is store-owned mutable storage with locked sharing.
- The registry interface retains OCI content digests and adds native archive exchange and index publication. Each platform builds its own image. Index assembly checks both manifests before publishing one tag.

## Alternatives considered

FreeBSD's Podman and Buildah provide independent behavioral references. Upstream BuildKit includes an experimental FreeBSD worker through containerd and runj. The pinned worker has no built-in FreeBSD bridge provider. The existing engine keeps lifecycle, mapping, storage, and networking in one ownership model. [FreeBSD OCI guide](https://docs.freebsd.org/en/books/handbook/containers/) · [BuildKit FreeBSD worker](https://github.com/moby/buildkit/blob/v0.35.1/docs/freebsd.md)

## Consequences

Managed network setup depends on administrator-owned PF anchor and forwarding settings. Deployment needs the paired CLI and frontend from the same build. Release evidence covers native process, mount, and network behavior independently of Dockerfile parsing.
