# flint

**Linux microVMs on Apple silicon, fast enough to feel local.**

flint runs real ARM64 Linux virtual machines on your Mac — not containers in a
shared Linux VM — with Firecracker-class boot times, millisecond snapshot
restores, and copy-on-write forks. `flint run alpine` should feel like
`docker run`, except `uname -a` says `aarch64 Linux` and the VM is yours.

> **Status: alpha (v0.1).** Apple silicon and macOS 15+ only. Built for trusted
> workloads — there is no security boundary between the guest and your Mac yet.
> See [Status and limitations](#status-and-limitations).

## Why

Containers are great until you need a kernel of your own, a different init, a
real IP stack, or reproducible state. Full VMs give you that, but traditionally
cost seconds of boot and gigabytes of disk. flint closes the gap:

- **~115 ms cold boot** to guest init on an M1 Pro.
- **~6 ms snapshot restore**, and a restore-to-guest-reply p50 of **28 ms**.
- **Forks are cheap:** 4 VMs forked from a snapshot in **124 ms**; in a probe,
  32 live clones of a 2 GiB guest added **~3 MB of private memory each**,
  because they share clean pages copy-on-write.
- **Works with the screen locked.** Snapshots are taken by our own
  Hypervisor.framework VMM, so macOS never wraps the save file in a
  Secure-Enclave-locked key. CI on a headless Mac just works.
- **No sudo, no helper daemon, no kernel extension.** Install to your home
  directory, run `flint`, and boot.

## Ten-second demo

```console
$ flint pull alpine
✓ docker.io/library/alpine:latest  pulled · 2.00 GiB · 1.71 s

$ flint run alpine -- uname -a
✓ hello  docker.io/library/alpine:latest · 2 vCPU · 512 MiB · net user  booted in 480 ms
Linux hello 6.1.155+ #1 SMP Thu Dec 18 15:12:13 UTC 2025 aarch64 Linux
hello removed · total 733 ms

$ flint snapshot base --name clean
✓ base  snapshot clean saved in 77 ms · 512.1 MiB

$ flint fork clean -n 3
NAME           STATE    BOOT
nimble-crane   running  38 ms
swift-marlin   running  41 ms
eager-jaguar   running  42 ms
forked 3 VMs from clean in 131 ms
```

Real output, M1 Pro / macOS 27.2.1, while other work was running on the same
machine. Times vary with load. The CLI's boot banner includes the daemon
round-trip and the APFS disk clone; the VMM itself reaches init in ~115 ms. The
fork rows were captured before the current integration build's post-restore
agent-sync regression; see [Status](#status-and-limitations).

## Install

macOS 15 (Sequoia) or newer on Apple silicon. The installer is a shell script;
no sudo and no Homebrew required:

```sh
curl -fsSL https://raw.githubusercontent.com/codyde/flint/main/install.sh | sh
```

It checks your Mac, downloads the latest release tarball, verifies its sha256,
installs into `~/.flint` (binaries in `~/.flint/bin`, guest assets in
`~/.flint/share/flint`), keeps `flint-vmm`'s hypervisor entitlement, and prints
the one line to add to your `PATH`. To install elsewhere:

```sh
curl -fsSL .../install.sh | sh -s -- --prefix /opt/homebrew
```

A Homebrew tap is prepared under `packaging/homebrew/` and will follow at
`codyde/homebrew-flint`. Until then, the installer is the supported path.

### Build from source

```sh
git clone https://github.com/codyde/flint
cd flint

# guest agent (static aarch64-musl)
rustup target add aarch64-unknown-linux-musl
(cd crates/flint-agent && cargo build --release --target aarch64-unknown-linux-musl)

# host binaries
cargo build --release -p flint -p flintd -p flint-vmm-bin
codesign -s - -f --entitlements flint.entitlements target/release/flint-vmm

# a guest kernel: build the pinned one, or use a prebuilt arm64 Image
images/kernel/build.sh
```

flint needs three host binaries — `flint` (CLI), `flintd` (daemon) and
`flint-vmm` (one process per VM) — plus a kernel `Image` and the
`flint-agent` guest binary. The release tarball has this layout:

```
flint-<version>-darwin-arm64/
  bin/{flint,flintd,flint-vmm}
  share/flint/{vmlinux,flint-agent}
  LICENSE  NOTICE  README.md
```

`flint` finds `flintd` and `flint-vmm` next to itself. Guest assets are looked
up under `~/.flint/assets` (or `FLINT_KERNEL`/`FLINT_AGENT`), and the installer
links the tarball's `share/flint/` copies there so no environment is needed.
Images are pulled from OCI registries at runtime and cached in `~/.flint/images`.

## Quickstart

```sh
flint doctor                       # every prerequisite, with a fix for each
flint pull alpine                  # pull + convert an OCI image (one time)
flint run                          # boot the default image, open a shell
flint run alpine -- uname -a       # run a command, exit with its status
flint run -d --name web alpine     # boot in the background
flint ls                           # NAME STATE IMAGE CPUS MEM PORTS AGE ID
flint exec web -- cat /etc/os-release
flint shell web                    # interactive PTY; Ctrl-] detaches
flint logs web --tail 20           # the guest console
flint cp ./app web:/usr/local/bin/app

flint snapshot web --name clean    # save state, ~100 ms for a small VM
flint fork clean -n 4              # 4 running clones, ~50 ms each
flint snapshots ls
flint stop web && flint rm web
```

Every read command takes `--json`. `flint --help` and `flint <command> --help`
are the reference; [docs/CLI.md](docs/CLI.md) has the long version.

Environment overrides: `FLINT_DATA_DIR`, `FLINT_SOCKET`, `FLINT_KERNEL`,
`FLINT_ROOTFS`, `FLINT_VMM`, `FLINT_INIT`, `FLINT_VM_BUDGET_MIB`. The daemon
also reads `~/.flint/config.json` (`flint daemon config set kernel …`).

## How it works

```
flint (CLI) ──HTTP/JSON over ~/.flint/flintd.sock──▶ flintd (daemon)
                                                       │ SQLite state, image store,
                                                       │ VM lifecycle, warm pools, events
                                                       ▼
                             one flint-vmm process per VM (HVF: one VM per process)
                               ├─ control socket: pause, resume, snapshot, stop, info
                               ├─ vsock UDS (Firecracker hybrid-vsock, both directions)
                               ├─ console log
                               └─ Hypervisor.framework: vCPUs, in-kernel GICv3,
                                  virtio-mmio blk/net/vsock/rng/balloon
                                                       ▼
                             guest: Linux 6.x arm64 + flint-agent (vsock port 5252)
```

- **Our own VMM.** `crates/hvf` (derived from libkrun, imported through
  ignition), `crates/vmm` and `crates/devices` drive Hypervisor.framework
  directly. We do not use Virtualization.framework, because its save files are
  encrypted with a key held by the Secure Enclave and cannot be restored while
  the screen is locked. See
  [docs/snapshots-and-forks.md](docs/snapshots-and-forks.md).
- **One process per VM.** HVF allows one VM per process, so `flint-vmm` owns a
  VM, its memory and devices. `flintd` supervises them and exposes a unix-socket
  HTTP API; the CLI auto-starts the daemon on first use.
- **Snapshots are plain files.** `vmstate`, `memory`, `gic`, `disk` and a
  manifest with a host fingerprint. Restore maps memory `MAP_PRIVATE`, so clones
  share clean pages until they write. A fingerprint mismatch falls back to a
  cold boot instead of crashing.
- **Guest contract.** `flint-agent` is PID 1: it mounts the essentials,
  configures networking, execs commands over vsock, and reseeds the clock and
  RNG after restore. The wire protocol is in
  [docs/PROTOCOL.md](docs/PROTOCOL.md).
- **Networking without sudo.** The VMM runs a userspace NAT gateway next to
  virtio-net (slirp-style, like gvproxy): outbound TCP/UDP/DNS/ICMP and
  `-p host:guest` port forwards, no root and no helper. vmnet.framework is
  supported only for people who install its privileged daemon. The CLI/daemon
  wiring for `-p` is still landing in v0.1; see the status note below.

More: [docs/architecture.md](docs/architecture.md) ·
[docs/getting-started.md](docs/getting-started.md) ·
[docs/faq.md](docs/faq.md).

## How flint compares

All of these are good tools; the difference is the shape of the abstraction and
where the snapshots come from.

| Tool | What it is | Where flint differs |
|---|---|---|
| **Docker Desktop** | Linux containers in one shared VM, with a polished GUI | flint gives each workload its own kernel and VM, with no container runtime in between. Docker is far more mature for building and sharing images. |
| **OrbStack** | Fast, polished containers and Linux VMs on macOS (closed source) | Similar speed goals. flint is Apache-2.0, VM-per-command, and treats snapshot/fork as first-class primitives rather than VM management features. |
| **Lima** | General-purpose Linux VMs with containerd/nerdctl, backs Colima | Lima boots in seconds and manages long-lived VMs. flint targets sub-second boot and millisecond restore/fork, and is not a Kubernetes/container runtime wrapper. |
| **Tart** | macOS and Linux VMs on Virtualization.framework, popular for CI | Tart excels at macOS images and CI fleets. Virtualization.framework snapshots need an unlocked screen; flint's HVF snapshots work locked. |
| **Firecracker** | Production microVM monitor for Linux/KVM, the serverless workhorse | The closest architectural cousin. Firecracker does not run on macOS; flint brings the model to Hypervisor.framework and adds developer-facing CLI, images and forks. |
| **libkrun** | Embeddable library for lightweight VMs/containers on macOS and Linux | flint's HVF layer descends from libkrun. libkrun is a library for other runtimes; flint is a batteries-included runtime with a daemon, CLI, image store and snapshot format. |

## Status and limitations

flint is **alpha**. It is useful today, but expect sharp edges.

- **Apple silicon + macOS 15+.** No Intel Macs, no Linux host. The VMM uses the
  in-kernel GICv3 API added in macOS 15.
- **ARM64 Linux guests only.** x86-64 images do not run; there is no emulation.
- **Trusted workloads only.** The guest is not yet a security boundary against
  the host. Do not run untrusted code in flint.
- **Images and networking work.** OCI `linux/arm64` images are pulled, flattened
  and turned into ext4 root disks at runtime (`flint pull alpine`); the VMM's
  userspace NAT gives guests outbound TCP/UDP/DNS and `-p host:guest` forwards
  with no sudo and no helper daemon. (`flint run` does not auto-pull yet; see
  [Status](#status-and-limitations).)
- **Snapshots are host-specific.** A snapshot records a host fingerprint (macOS
  build, chip). Restoring elsewhere cold-boots instead. Snapshots are not a
  portable image format yet.
- **Fork semantics are honest but not magic.** Clones share clean memory
  copy-on-write and get fresh disk copies. Hostnames and some device state come
  from the snapshot; entropy is reseeded by the agent, and the VMM logs a warning
  if the guest listener cannot be reached.
- **Single-user daemon.** `~/.flint/flintd.sock` is mode 0600, unix-socket only.
  No multi-user mode, no TCP listener, no Kubernetes integration.
- **Fork CLI is alpha.** The VMM restores a snapshot in ~6 ms and the memory
  sharing is real, but the daemon's post-restore `configure`/`sync` step with
  the guest agent is still being hardened; in some builds `flint fork` leaves
  clones in the `error` state. See
  [docs/dx-review.md](docs/dx-review.md) for the current state.
- **`flint run` does not auto-pull.** Pull first (`flint pull alpine`); the
  error tells you so. Auto-pull is a small change we intend to make.
- **Images are large by default.** The image store builds a sparse 2 GiB root
  disk regardless of the layer content; `flint images` reports logical size, and
  APFS clones keep the physical cost low.
- **The CLI is young.** Directory `cp`, terminal resize after attach, and
  multi-version snapshots are known gaps. See [docs/CLI.md](docs/CLI.md) and
  [docs/dx-review.md](docs/dx-review.md).

## Documentation

- [Getting started](docs/getting-started.md)
- [Architecture](docs/architecture.md)
- [Snapshots and forks](docs/snapshots-and-forks.md)
- [CLI and daemon reference](docs/CLI.md)
- [Protocols](docs/PROTOCOL.md)
- [FAQ](docs/faq.md)
- [First-run DX review](docs/dx-review.md)

## Contributing

Contributions are welcome. We use the Developer Certificate of Origin: sign off
every commit with `git commit -s`. Read [CONTRIBUTING.md](CONTRIBUTING.md),
[SECURITY.md](SECURITY.md) and [CODE_OF_CONDUCT.md](CODE_OF_CONDUCT.md).

```sh
cargo fmt --all
cargo clippy --workspace --all-targets
cargo test -p flint-api -p flint-client -p flintd -p flint
```

Tests that need real hardware are gated behind a self-hosted macOS runner with
HVF; GitHub's hosted macOS runners are VMs without nested virtualization.

## Acknowledgements

flint stands on a lot of shoulders:

- **[ignition](https://github.com/vadika/ignition)** — the HVF-native VMM this
  project started from; `crates/{arch,hvf,devices,vmm,...}` originate there.
- **[libkrun](https://github.com/containers/libkrun)** — ignition's HVF backend
  derives from libkrun, and its design informs ours.
- **[Firecracker](https://github.com/firecracker-microvm/firecracker)** — the
  microVM model, the hybrid-vsock protocol, and the kernel config lineage.
- **[rust-vmm](https://github.com/rust-vmm)** — virtio and vhost building blocks.
- The Linux kernel and Alpine teams, whose work makes the guest side boring.

Attribution details are in [NOTICE](NOTICE).

## License

Apache-2.0. See [LICENSE](LICENSE).
