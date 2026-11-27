# alpine-3.24.4 compat image

A FreeBSD 15.1 image that Shert uses in place of `alpine:3.24.4`. It contains the `pkg`
package manager and an `apk` shim at `/usr/local/bin/apk`. The shim supports only
`apk add --no-cache` with `curl`, `ca-certificates` or both, mapped to the FreeBSD packages
`curl` and `ca_root_nss`. Any other input fails before `pkg` runs.

Build it. Bootstrapping `pkg` needs network access:

```sh
shert build --network bridge -t <registry>/shert/alpine:3.24.4 images/alpine-3.24.4
```

Push the image to a registry, then map the Alpine reference to its digest in the project's
`shert-images.toml`:

```toml
version = 1
[[image]]
from = "alpine:3.24.4"
targets = { arm64 = "<registry>/shert/alpine@sha256:<digest>" }
```
