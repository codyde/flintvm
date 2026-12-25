# flintvm guest kernel

flintvm boots its own arm64 Linux kernel, built from a pinned kernel.org tarball
with a checked-in config. No modules: every driver the VMM exposes is built in,
so the `Image` can be handed straight to `flintvm-vmm`.

| | |
|---|---|
| Version | **6.18.67** (LTS) |
| Source | <https://cdn.kernel.org/pub/linux/kernel/v6.x/linux-6.18.67.tar.xz> |
| Tarball sha256 | `5101aecb9198c8153f6915b5f5186333b8e5f01b7f19ae465f39c14dc3a0a54c` |
| Toolchain | clang/lld 18.1.3 (`make LLVM=1 ARCH=arm64`) |
| Image size | 18,266,624 bytes (17.4 MiB) |
| Image sha256 | `128a279a921cf965b9542b6ce9c84125687a837acc45b33163f9fd193dd9c073` |
| `uname` | `6.18.67-flint` |

`kernel.env` holds the pins. `config-flint-aarch64` is the complete resolved
config (not a fragment): it is copied into the tree, `olddefconfig` runs to
resolve any dependency changes, and `build.sh` **fails** if `scripts/diffconfig`
shows that the checked-in config drifted.

## Build

On a Debian/Ubuntu x86_64 host:

```bash
apt-get install -y build-essential clang lld llvm flex bison bc \
    libssl-dev libelf-dev cpio xz-utils curl
./build.sh                    # ~10 min on 4 vCPUs, ~25 min on 11 vCPUs with 8 jobs
```

Environment knobs: `JOBS`, `LLVM`, `WORK` (source/tarball cache), `OUT`
(default `out/`). `LLVM=1` uses the tools on PATH; the release workflow sets
`LLVM=-18` to select clang-18/lld-18/llvm-*-18, and sets
`RUSTC=HOSTRUSTC=RUSTDOC=BINDGEN=PAHOLE=/bin/false` so the kernel never probes
the runner's newer Rust or pahole. The script downloads and verifies the
tarball, builds `arch/arm64/boot/Image`, and prints its size and sha256. It pins
`KBUILD_BUILD_TIMESTAMP`, `KBUILD_BUILD_USER/HOST`, `SOURCE_DATE_EPOCH` and
`KBUILD_BUILD_VERSION=1`, so rebuilding in an existing tree does not change the
`#N SMP` string. Two builds of this config on the reference box (fresh
extraction and same-tree rebuild) produced the identical sha256.

Output: `out/flint-kernel-6.18.67-arm64`.

## Config provenance

The base is Firecracker's
[`microvm-kernel-ci-aarch64-6.1.config`](https://github.com/firecracker-microvm/firecracker/blob/main/resources/guest_configs/microvm-kernel-ci-aarch64-6.1.config)
(Apache-2.0, Copyright Amazon.com, Inc. or its affiliates; NOTICE in
`third_party/licenses/firecracker-NOTICE.txt`), resolved for 6.18.67 with
`olddefconfig`. It already carries the microVM set we
need, and we verified each of these in the final config:

- **Virtio:** `VIRTIO_MMIO`, `VIRTIO_PCI` (+ `PCI_HOST_GENERIC`), `VIRTIO_BLK`,
  `VIRTIO_NET`, `VIRTIO_CONSOLE`, `VIRTIO_BALLOON`, `HW_RANDOM_VIRTIO`,
  `VSOCKETS`/`VIRTIO_VSOCKETS`.
- **Storage/fs:** ext4, overlayfs, FUSE, devtmpfs, tmpfs, proc/sysfs, PTYs.
- **Containers:** namespaces (PID/NET/IPC/UTS/USER), cgroups v2 (cpu, cpuset,
  memory, pids, device, freezer, perf, BPF, net prio/classid), seccomp filter,
  bridge/veth/br_netfilter, conntrack/NAT, iptables filter/nat/mangle,
  nftables + `xt_compat`, `xt_addrtype`, `xt_conntrack`, `xt_MASQUERADE`,
  `xt_REDIRECT`.
- **VMGenID:** `CONFIG_VMGENID=y`.

flintvm's additions on top of the Firecracker base:

| Symbol | Why |
|---|---|
| `NET_9P`, `NET_9P_VIRTIO`, `9P_FS`, `9P_FS_POSIX_ACL`, `9P_FS_SECURITY` | optional host shares |
| `VIRTIO_FS` | optional virtiofs shares |
| `NF_TABLES_INET`, `NFT_MASQ`, `NFT_REDIR`, `NFT_REJECT`, `NF_TABLES_IPV6`, `NF_TABLES_ARP`, `NFT_FIB_*` | nftables NAT/fib so `dockerd`'s iptables-nft rules initialize |
| `NETFILTER_XTABLES_LEGACY`, `IP_NF_IPTABLES_LEGACY`, `IP6_NF_IPTABLES_LEGACY` | legacy iptables compatibility |
| `IP_NF_FILTER`, `IP_NF_MANGLE`, `IP_NF_NAT`, `IP_NF_TARGET_MASQUERADE`, `IP_NF_RAW`, ARP tables, `IP6_NF_*` equivalents, `IP_NF_TARGET_REDIRECT` | docker bridge NAT/filter port forwarding |
| `IP_VS`, `IP_VS_NFCT`, `IP_VS_PROTO_*`, `IP_VS_RR`, `NETFILTER_XT_MATCH_IPVS` | Docker Swarm/IPVS and a clean `check-config.sh` |
| `IKCONFIG`, `IKCONFIG_PROC` | `/proc/config.gz` for `flintvm doctor`/debugging |
| `NETFILTER_XT_MATCH_PHYSDEV`, `NETFILTER_XT_MATCH_COMMENT`, `NETFILTER_XT_MATCH_MULTIPORT` | iptables rules Docker installs |
| `CONFIG_LOCALVERSION="-flint"` | identifies our kernel in `uname` |

4 KiB pages (`ARM64_4K_PAGES=y`) match what the VMM currently places in the
FDT. `CONFIG_MODULES` is not set and `build.sh` refuses to build if that
changes.

## CI and release

The release kernel job (`.github/workflows/kernel.yml`) installs
`clang-18 lld-18 llvm-18` explicitly and builds with the pinned env above. It
runs `filter-drift.awk` before failing on config drift: compiler-derived symbols
(`CC_*`, `CLANG_VERSION`, `LLVM_VERSION`, `GCC_VERSION`, `RUSTC_*`, `*_RUSTC`,
`RUST_*`, `AS_*`, `LD_*`, `TOOLCHAIN_*`, `PAHOLE_VERSION`) are reported but
ignored, while any real feature change (e.g. `NFT_MASQ`) still fails.
`test-drift-filter.sh` unit-tests that boundary and is run by the job.

After building, CI compares the Image sha256 with `KERNEL_IMAGE_SHA256` from
`kernel.env`. This reference build matched exactly (`128a279a…`, 13m22s on a
2 vCPU Ubuntu 24.04 box with the CI env). If a future runner produces a
different Image, the job reports the difference as a build check and the
release job is skipped; the Mac-built tarball remains authoritative.
`workflow_dispatch` (input `tag`) runs the kernel build only, with no release
upload.

An Image that matches the pin is cached on `main`, keyed on this directory, the
workflow and the toolchain packages. Tag builds reuse it after checking its
sha256 again, and build from source when it is missing or differs.
`workflow_dispatch` on the release workflow always builds.

## Verification (M1 Pro, flintvm-vmm from main)

A 256 MiB Alpine disk with the spike init, `--mem 512 --smp 1`, vsock UDS and
control socket:

| | flintvm 6.18.67 | Firecracker CI 6.1.155 |
|---|---|---|
| Image size | 18,266,624 B | 17,111,552 B (+6.7 %) |
| boot → `FLINTVM_READY` | 162 ms (median of 3; 154–198) | 270 ms (median; 245–274) |
| boot → vsock `pong` | 163 ms (median; 154–218) | 278 ms (median; 255–285) |
| snapshot (512 MiB) | 0.4–0.6 s | 0.6–0.7 s |
| restore → ping, 10× | 25–60 ms, mean 38.3 ms | – |

The kernel prints `Linux version 6.18.67-flint (flint@flint) (Ubuntu clang
version 18.1.3 …) #1 SMP 2024-01-01 00:00:00 UTC`, mounts the ext4 root, brings
up all four `virtio_mmio` devices, and answers Firecracker-style vsock
`CONNECT 1024` + `ping` with `pong`. Ten consecutive restores of the snapshot
all answered vsock and reported `"state":"running"`. Boot timings are noisy on
the shared M1; the table uses three back-to-back runs of each kernel. flintvm's
kernel was faster than the CI kernel in every paired run, including earlier
windows (284→295 ms vs 297→325 ms).

## Bench

`bench.py` is the script used for the numbers above. It drives `flintvm-vmm`
over the control socket and the Firecracker-style vsock UDS, and expects a
guest whose init listens on vsock port 1024 and answers `ping` with `pong`
(the spike init does):

```bash
python3 bench.py cold <flintvm-vmm> <kernel-Image> <alpine.ext4> <workdir>
python3 bench.py restore <flintvm-vmm> <workdir>/store s 10
```

`cold` prints time to `FLINTVM_READY`, time to the first vsock `pong`, takes a
snapshot named `s`, then stops the VM. `restore` restores it N times, timing
each restore to a control-socket `info` and to a vsock `pong`.

## VMGenID

The kernel has `CONFIG_VMGENID=y`, but the current VMM does not put a
`vmgenid` node in the device tree. A serial shell in the guest shows only:

```
/sys/bus/platform/devices: 9000000.uart 9002000.virtio_mmio 9003000.virtio_mmio
                           9004000.virtio_mmio timer psci serial8250
```

and the boot log has no `vmgen` lines. Cloned/restored guests therefore cannot
reseed from VMGenID yet; the VMM needs to expose the device (and the guest
kernel driver binds to it) before we can rely on it for fork entropy.

## Updating the kernel

1. Bump `KERNEL_VERSION`, `KERNEL_URL`, `KERNEL_SHA256` in `kernel.env`.
2. Build once; copy the resulting `linux-X/.config` over
   `config-flint-aarch64` (this keeps the file fully resolved).
3. Rebuild and confirm `scripts/diffconfig` is empty.
4. Record the new Image sha256 in `kernel.env` and
   `crates/flint-image/src/assets.rs` (`KERNEL_*` constants).
5. Test on the M1 (boot, snapshot, restore, ping) before publishing the asset.

## Source bundle

`SOURCE.md` is the GPL corresponding-source statement for the shipped Image
(upstream URL + sha256, config, build command, no local patches).
`source-bundle.sh` assembles the release artifact:

```bash
./source-bundle.sh                  # unmodified tarball + build recipe (~148 MiB)
./source-bundle.sh --metadata-only  # URL + sha + recipe for a written source offer
```

Both print the bundle sha256; attach the full bundle (or the metadata one plus
the pinned URL) next to any published kernel Image.

## License

The Linux kernel is GPL-2.0. The `Image` produced here is a Linux kernel
binary and is distributed under GPL-2.0; its corresponding source is the
unmodified kernel.org tarball pinned in `kernel.env` built with
`config-flint-aarch64` (there are no local patches). `build.sh`, the config and
`bench.py` are Apache-2.0 like the rest of flintvm. Publish the tarball URL and
config alongside any kernel Image asset so recipients can rebuild it.
