# Corresponding source for flintvm guest kernels

This directory is the complete build recipe for the kernel Image flintvm ships.
The kernel binaries are GPL-2.0; the scripts and config here are Apache-2.0.

## The binary

| | |
|---|---|
| Asset | `flint-kernel-6.18.67-arm64` |
| sha256 | `128a279a921cf965b9542b6ce9c84125687a837acc45b33163f9fd193dd9c073` |
| Size | 18,266,624 bytes |
| `uname -r` | `6.18.67-flint` |

## The source

| | |
|---|---|
| Upstream | Linux 6.18.67 (kernel.org) |
| Tarball | <https://cdn.kernel.org/pub/linux/kernel/v6.x/linux-6.18.67.tar.xz> |
| sha256 | `5101aecb9198c8153f6915b5f5186333b8e5f01b7f19ae465f39c14dc3a0a54c` |
| Local patches | **none** |
| Config | `config-flint-aarch64` (in this directory; derived from Firecracker's `microvm-kernel-ci-aarch64-6.1.config`, Apache-2.0, Copyright Amazon.com, Inc. or its affiliates) |
| Build script | `build.sh` (in this directory) |
| Toolchain | Ubuntu 24.04, clang/lld/llvm 18.1.3, GNU make 4.3 |

The Image is exactly the upstream 6.18.67 tree configured with
`config-flint-aarch64` and built with:

```bash
make ARCH=arm64 LLVM=1 Image
```

No source files are modified. `build.sh` downloads and verifies the tarball,
copies the config, refuses config drift or `CONFIG_MODULES`, and pins
`KBUILD_BUILD_TIMESTAMP`, `KBUILD_BUILD_USER/HOST`, `SOURCE_DATE_EPOCH` and
`KBUILD_BUILD_VERSION` so the binary is reproducible with this toolchain.

## Rebuild

```bash
./build.sh
```

Or from the release source bundle:

```bash
tar -xf flint-kernel-6.18.67-source.tar.xz
cd flint-kernel-6.18.67-source
WORK=$PWD OUT=out ./build.sh
sha256sum out/flint-kernel-6.18.67-arm64
```

## Source bundle

`source-bundle.sh` assembles the corresponding-source archive to attach to a
release:

```bash
./source-bundle.sh                 # downloads + verifies the tarball (~148 MiB)
./source-bundle.sh --metadata-only # URL + sha + build files, no tarball
```

The full bundle contains the unmodified kernel tarball, `COPYING.linux`
(GPL-2.0 text), `config-flint-aarch64`, `build.sh`, `filter-drift.awk`,
`test-drift-filter.sh`, `kernel.env`, `bench.py`, the README and this file. The script
prints the bundle's sha256 so it can be recorded next to the Image asset. The
metadata-only variant is for a written source offer; it contains the pinned URL
and sha256 instead of the tarball.

## Attribution

`config-flint-aarch64` starts from Firecracker's
[`microvm-kernel-ci-aarch64-6.1.config`](https://github.com/firecracker-microvm/firecracker/blob/main/resources/guest_configs/microvm-kernel-ci-aarch64-6.1.config)
(Apache-2.0, Copyright Amazon.com, Inc. or its affiliates) and is resolved for
Linux 6.18.67 with `olddefconfig`; flintvm's changes are listed in `README.md`.
See `NOTICE` and `THIRD_PARTY.md` at the repository root and
`third_party/licenses/firecracker-NOTICE.txt`.

## License

Linux is GPL-2.0-only (with the Linux syscall note; see `COPYING.linux`). If you redistribute a kernel Image built from these files,
redistribute the corresponding source (the tarball above) and this build recipe
alongside it, as required by GPL-2.0. The scripts, config and documentation in
this directory are Apache-2.0, matching the rest of flintvm.
