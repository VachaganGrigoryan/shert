# M4 Compose and Docker client validation

Run as root on disposable FreeBSD 15.1 amd64 and arm64 guests with the M3
managed network host setup. Install the FreeBSD Docker CLI 29.7.2 and Docker
Compose 5.5.0 ports. The SDK fixture uses Moby client 0.5.1. The gate builds a
native static two-service fixture for each architecture from scratch.

~~~
go run ./cmd/shert-validate -m1=false -m2=false -m3=false
~~~

Run the validator without flags for the M1–M4 release gates from the same
release binary pair. M4 writes its validation and command transcripts under
artifacts/m4/freebsd-ARCH/ by default. Set SHERT_M4_DOCKER and
SHERT_M4_DOCKER_CONFIG to use an isolated Docker CLI installation.

The gate compares normalized Compose JSON with the pinned client and exercises
local builds, service names and aliases, a loopback HTTP publication, and
durable volume contents. It also checks detached and foreground Compose,
snapshot and follow logs, Ctrl-C, and cleanup. The Docker CLI and Go SDK
exercise version negotiation, lifecycle, exec exit codes, and pre-start attach.
The guest state comparison includes dying jails, interfaces, mounts, PF state,
and network leases.

## Manual workflows

Use the same Shert store in both commands when preloading a native image for
Docker clients. Give the Unix socket a short path in a root-owned directory
with mode 0700. Use a different project name per workflow.

~~~
shert compose config --format json
shert compose up --build -d
shert compose logs -f
shert compose down
~~~

~~~
shert serve --socket /var/run/shert/docker.sock
~~~

In a separate terminal with access to that socket:

~~~
export DOCKER_HOST=unix:///var/run/shert/docker.sock
docker version
docker compose -p example-client up --no-build --pull never
docker compose -p example-client logs -f
docker compose -p example-client down
~~~

Named volumes survive ordinary down. Use down -v to remove project volumes.
Engine-side builds and pulls, upstream changed-config recreation, multi-network
attachment, health-gated dependencies, bidirectional TTY, and remote transports
are outside this contract.

The arm64 guest demo is in `/work/shert-m4-demo`. It includes a native
`compose.yaml`, a prebuilt-image `compose.client.yaml`, and a `Dockerfile`.
`./demo native logs -f` follows the native stack. See the guest's README
for the client workflow.

## Engine API contract

Use the `/v1.44` prefix. Ping and version also accept unversioned requests.
The server identifies itself as Shert and reports the native OS and architecture.

| Routes | M4 behavior |
| --- | --- |
| `HEAD/GET /_ping`, `GET /version`, `GET /info` | Negotiation and engine identity |
| `GET /images/json`, `GET /images/{ref}/json` | Locally available native images |
| `POST /containers/create`, `GET /containers/json`, `GET /containers/{id}/json` | Create from local images, list and inspect with Compose labels and one network endpoint |
| `POST /containers/{id}/{start,stop,kill,wait}`, `DELETE /containers/{id}` | Lifecycle with graceful SIGTERM, explicit kill, and `not-running` wait |
| `GET /networks`, `POST /networks/create`, `GET/DELETE /networks/{id}` | Local bridge network creation, lookup, filters, and teardown |
| `GET /volumes`, `POST /volumes/create`, `GET/DELETE /volumes/{name}` | Named local volumes and lifecycle guards |
| `GET /containers/{id}/logs`, `POST /containers/{id}/attach` | Snapshot and follow logs, plus output-only upgraded attach, including before start |
| `GET /events` | Filtered container lifecycle events with labels and a bounded history |
| `POST /containers/{id}/exec`, `POST /exec/{id}/start`, `GET /exec/{id}/json` | Non-TTY output streaming and exit status |

## Verification record

The M4 gate exited 0 on FreeBSD 15.1 arm64 in 644.35 seconds and on amd64 in
704.79 seconds. Both used Rust 1.100.0, Go 1.27.3, Docker CLI 29.7.2, and
Docker Compose 5.5.0. The input source SHA-256 was
`91a33f0059d8fb356882dc1658c8aaeaa14bd72a325c379bbe7dcad70b8918b8`.
Evidence, binary SHA-256 digests, and the matching packages are under
`artifacts/m4/freebsd-{arm64,amd64}/`.

M1, M2, and M3 also exited 0 on both guests using the same release pair as M4.
See `final-gates.log` for each architecture's commands, exit statuses, and
binary digests. The M4 gate compares active, dying, and host-side resources
against its starting inventory. The M2 interrupted-build check also uses a
baseline so it can verify cleanup with the existing demo running.

### Native reference on arm64

The pinned Docker CLI negotiated API 1.44 with the FreeBSD Podman 5.8.10
service over a private Unix socket. Docker Compose 5.5.0 started both services
from Shert's OCI archive and returned both startup log streams. The loopback
HTTP request timed out under the existing guest PF configuration. Compose
removed both jails, the volume, and the network with `down -v`. See
`artifacts/m4/freebsd-arm64/reference-podman.log`.
