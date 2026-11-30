# Install the Apple Silicon developer preview

The preview runs `darwin/arm64` Mach-O workloads on the host macOS kernel.
Use a regular user account on an Apple Silicon Mac. The initial validation
target is macOS 27.2.1 build `26B131`.

## Install with Homebrew

Install the engine and its paired frontend from the
[Shert Homebrew tap](https://github.com/VachaganGrigoryan/homebrew-tap).

```sh
brew install vachagangrigoryan/tap/shert
export SHERT_EXPERIMENTAL_DARWIN=1
shert doctor
```

## Install from the release archive

Download the arm64 archive and `SHA256SUMS` from the [GitHub releases](
https://github.com/VachaganGrigoryan/shert/releases). Check the archive before
extracting it.

```sh
shasum -a 256 -c SHA256SUMS
mkdir -p "$HOME/.local/shert"
tar -xzf shert-0.1.0-macos-arm64.tar.gz -C "$HOME/.local/shert"
export PATH="$HOME/.local/shert:$PATH"
export SHERT_EXPERIMENTAL_DARWIN=1
shert doctor
```

Keep `shert` and `shert-frontend` in the same directory. The default image and
container store is `~/Library/Application Support/Shert`. Use `--root` to select
a separate user-owned mode-0700 store. On builds with the expanded diagnostics,
`shert doctor` checks the launcher, paired frontend and store readiness without
creating the store. Pass `--root` before `doctor` to check a different location.
For named containers on preview 1, use a short store path if the macOS Unix
control socket path exceeds its limit.

## Run a native workload

Save this file as `hello.c` and compile it on your Mac.

```c
#include <stdio.h>
int main(void) {
    puts("hello from Darwin");
    return 0;
}
```

```sh
clang -o hello hello.c
```

Save this file as `Shertfile` in the same directory.

```dockerfile
FROM scratch
COPY hello /hello
CMD ["/hello"]
```

```sh
shert build -t hello-darwin .
shert run --rm hello-darwin
```

The preview uses the host macOS system libraries. The command and initial
working directory are resolved inside the image. Absolute paths used by the
workload have normal macOS meanings. Use image-relative paths to access
declared named volumes. The preview blocks direct workload network access and
allows fork/exec children. Workloads using `posix_spawn` or job control need a
different launch method.

A Compose service can opt into one explicit `127.0.0.1:HOST:TARGET` TCP mapping.
Shert passes the service its Unix listening descriptor in `SHERT_LISTEN_FD`.
See the [native Compose gate](../validation/macos/compose-smoke.sh) for a small
service and named-volume example.

## Native images and registry use

Current source builds of the preview support `shert login`, `pull`, `push`
and `manifest inspect` for native images. Image selection requires
`darwin/arm64`. A build or Compose project can fetch a missing image
when the reference is pinned by digest. Pull a mutable tag explicitly
before using it in a native build or Compose project.
