# M1 native preview validation

Run in two local FreeBSD 15.1 UTM guests. Use Hardware Virtualization for ARM64 and QEMU emulation for AMD64 on Apple Silicon. Give each guest at least 6 GiB of memory and 16 GiB of storage. Configure guest internet access for upstream image and dependency downloads. Shert's build and runtime jails disable IP networking.

Use Rust 1.100.0 and Go 1.27.3 for the initial release validation. Run from the repository checkout as root inside each guest. The Go tool builds the preview pair, runs the Rust and Go unit suites, and drives the guest acceptance tests.

```sh
go run ./cmd/shert-validate
```

The default output directory is `artifacts/m1/freebsd-amd64` or `artifacts/m1/freebsd-arm64` in the guest's checkout. Collect the `shert-freebsd-ARCH.tar.gz` archive, `validation.log`, and `commands.log` from each guest. The logs record the toolchains, the workloads, the exact commands, and their exit status. A release requires a passing run in both guests.

The suite pulls FreeBSD's official base and checks native manifest selection and jailed userland. It builds the same recipe from both filenames, checks file selection and ignore precedence, pushes to a disposable loopback registry, and runs images pulled by digest into empty stores. Lifecycle tests cover separate logs, status propagation, graceful and forced stop, automatic removal, and recovery after the caller is killed.

Shert exclusively manages devfs mounts inside its private instance directories. Once a mount is established, the engine records its FreeBSD filesystem ID and checks it before unmounting. Recovery uses the private path to reconcile a mount interrupted before that ID was saved.

The local AMD64 guest used QEMU's `max` CPU and `OPENSSL_ia32cap=0` for the gate. The OpenSSL setting worked around a crash in the emulated guest.

## Verification record

Both local FreeBSD 15.1 guests passed on 2026-11-27 using Rust 1.100.0 and Go 1.27.3. On each guest, `cargo test --locked` passed all 13 Rust tests, `go test ./...` exited 0, and `go run ./cmd/shert-validate` exited 0 after building the release pair and passing the native suite.

| UTM guest | Native suite | Generated evidence directory |
| --- | --- | --- |
| FreeBSD `arm64`, hardware virtualization | `TestM1` passed in 51.73 s | `artifacts/m1/freebsd-arm64/` |
| FreeBSD `amd64`, software emulation | `TestM1` passed in 230.97 s | `artifacts/m1/freebsd-amd64/` |
