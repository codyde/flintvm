# flint

**Linux microVMs on Apple silicon, fast enough to feel local.**

flint runs real ARM64 Linux virtual machines on your Mac — not containers in a
shared Linux VM — with Firecracker-class boot times, millisecond-scale snapshot
restores, and copy-on-write forks. `flint run alpine` should feel like
`docker run`, except `uname -a` says `aarch64 Linux` and the VM is yours.

> **Status: 1.0.0.** Apple silicon and macOS 15+ only. Built for
> trusted workloads — there is no security boundary between guest and Mac yet.
> See [Status and limitations](#status-and-limitations).

## Why

Containers are great until you need a kernel of your own, a different init, a
real IP stack, or reproducible state. Full VMs traditionally cost seconds of
boot and gigabytes of disk. flint closes the gap:

- **Cold boot p50 122 ms (1 vCPU) / 151 ms (2 vCPU)** to guest init, measured
  on the raw VMM with a 512 MiB guest; snapshots take 37–100 ms.
- **Restore → guest reply 18.9 ms p50** (19.9 ms p90, n=50), and a fork fan-out
  of 8 / 16 / 32 clones in 37 / 72 / 115 ms at the VMM; `flint fork -n 8`
  lands in ~110–130 ms through the CLI.
- **Dense:** 64 of 64 idle 512 MiB clones ran with a 395.5 MiB total footprint
  (~6.1 MiB each) and no vCPU spin.
- **Sub-millisecond control:** exec round trip 0.66 ms p50, agent ping 0.24 ms
  p50 over vsock.
- **~556–714 MiB/s guest network throughput** through the userspace NAT — no sudo,
  no helper daemon.
- **Steady:** 0 failures across ~1,800 VM lifecycles in the soak and 4-vCPU
  restore runs.
- **Works with the screen locked.** Snapshots come from our own
  Hypervisor.framework VMM, so macOS never wraps the save file in a
  Secure-Enclave-locked key. CI on a headless Mac just works.
- **No sudo, no helper daemon, no kernel extension.** Install into your home
  directory and boot.
- **Docker inside the VM.** The pinned kernel has cgroup v2 and nftables NAT, so
  a plain `dockerd` starts in a guest (no flags, no privileged helper on the
  host).

## Ten-second demo

```console
$ flint run alpine -- uname -a
image alpine is not local; pulling it
...
done: image ready in 1567 ms
✓ brave-ibex  alpine:latest · 2 vCPU · 512 MiB · net user  booted in 158 ms
Linux brave-ibex 6.18.67-flint #1 SMP 2024-01-01 00:00:00 UTC aarch64 Linux
brave-ibex removed in the background · total 1.76 s

$ flint run -d --name app alpine
✓ app  alpine:latest · 2 vCPU · 512 MiB · net user  booted in 148 ms
app

$ flint snapshot app --name clean
✓ app  snapshot clean saved in 140 ms · 2.50 GiB logical

$ flint fork clean -n 8
NAME          STATE    BOOT
hidden-tapir  running  568 ms
wild-falcon   running  569 ms
spry-orca     running  574 ms
fancy-finch   running  577 ms
silent-wren   running  573 ms
witty-lynx    running  574 ms
rosy-whale    running   85 ms
solar-marlin  running  569 ms
forked 8 VMs from clean in 604 ms
```

Real output from the 1.0.0 build on an M1 Pro / macOS 27.2.1 (shared testbed).
The official benchmark run — cold boot p50 122 ms (1 vCPU) / 146 ms (2 vCPU),
`flint run alpine -- echo hi` p50 ~200 ms, fork 8 ~110–130 ms, 64 idle clones
in 393 MiB, 714 MiB/s network — is in [docs/benchmarks.md](docs/benchmarks.md).
Host load moves these numbers; the first run includes the image pull.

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

A Homebrew formula is prepared under `packaging/homebrew/flint.rb` for the
`codyde/homebrew-flint` tap. Until the tap is published, the installer is the
supported path.

### Build from source

```sh
git clone https://github.com/codyde/flint
cd flint

# guest agent (static aarch64-musl, reproducible)
crates/flint-agent/scripts/build-agent.sh

# host binaries
cargo build --release -p flint -p flintd -p flint-vmm-bin
codesign -s - -f --entitlements flint.entitlements target/release/flint-vmm

# the pinned guest kernel (Linux build host), or a prebuilt arm64 Image
images/kernel/build.sh
```

The release tarball has this layout:

```
flint-<version>-darwin-arm64/
  bin/{flint,flintd,flint-vmm}
  share/flint/{vmlinux,flint-agent}
  LICENSE  NOTICE  README.md
```

`flint` finds `flintd` and `flint-vmm` next to itself and guest assets at
`<exe>/../share/flint` (or `$FLINT_ASSETS`), falling back to
`~/.flint/assets`. Images are pulled from OCI registries at runtime and cached
in `~/.flint/images`.

## Quickstart

```sh
flint doctor                       # every prerequisite, with a fix for each
flint run                          # boot the default image, open a shell
flint run alpine -- uname -a       # run a command, exit with its status
flint run --name web -p 8080:80 nginx
flint run -d --name web alpine     # boot in the background
flint run --net dev -- pip install requests   # egress allowlist (registries, git)
flint run --net none -- ip addr    # no egress at all; forwards still work
flint ls                           # NAME STATE IMAGE CPUS MEM PORTS AGE ID
flint exec web -- cat /etc/os-release
flint shell web                    # interactive PTY; Ctrl-] detaches
flint connect web 5252             # raw guest vsock (agent); Ctrl-] detaches
flint logs web --tail 20           # the guest console
flint cp ./src web:/srv/src        # files and directories

flint snapshot web --name clean    # ≤2 vCPU VMs (see limits)
flint fork clean -n 8              # 8 running clones, parallel restore
flint snapshots ls
flint stop web && flint rm web
```

`flint run` auto-pulls a missing image (progress on stderr; `-q` silences it).
Every read command accepts `--json`; `ls --filter label=k=v` filters by label.
`flint --help` and `flint <command> --help` are the reference;
[docs/CLI.md](docs/CLI.md) has the long version.

Environment overrides: `FLINT_DATA_DIR`, `FLINT_SOCKET`, `FLINT_KERNEL`,
`FLINT_AGENT`, `FLINT_ASSETS`, `FLINT_VMM`, `FLINT_NET`,
`FLINT_VM_BUDGET_MIB`, `FLINT_NET_PRESETS`. The daemon also reads `~/.flint/config.json`
(`flint daemon config set kernel …`).

## How it works

```
flint (CLI) ──HTTP/JSON over ~/.flint/flintd.sock──▶ flintd (daemon)
                                                       │ SQLite state, image store,
                                                       │ VM lifecycle, snapshots, events
                                                       ▼
                             one flint-vmm process per VM (HVF: one VM per process)
                               ├─ control socket: pause, resume, snapshot, stop, info
                               ├─ vsock UDS (Firecracker hybrid-vsock, both directions)
                               ├─ console + vmm logs
                               └─ Hypervisor.framework: vCPUs, in-kernel GICv3,
                                  virtio-mmio blk/net/vsock/rng/balloon
                                                       ▼
                             guest: Linux 6.18.67-flint + flint-agent (vsock 5252)
```

- **Our own VMM.** `crates/hvf` (derived from libkrun, imported through
  ignition), `crates/vmm` and `crates/devices` drive Hypervisor.framework
  directly. We do not use Virtualization.framework, because its save files are
  encrypted with a key held by the Secure Enclave and cannot be restored while
  the screen is locked. See [docs/snapshots-and-forks.md](docs/snapshots-and-forks.md).
- **One process per VM.** HVF allows one VM per process, so `flint-vmm` owns a
  VM, its memory and devices. `flintd` supervises them and exposes a unix-socket
  HTTP API; the CLI auto-starts the daemon on first use.
- **Snapshots are plain files.** `vmstate`, `memory`, `gic`, `disk`, and a
  manifest. Restore maps memory `MAP_PRIVATE`, so clones share clean pages until
  they write. The vsock transport is explicitly reset on restore so a clone's
  agent connection starts clean.
- **Guest contract.** `flint-agent` is PID 1: it mounts the essentials,
  configures networking, execs commands over vsock, and reseeds the clock and
  RNG after restore. The wire protocol is in [docs/PROTOCOL.md](docs/PROTOCOL.md).
- **Networking without sudo.** A userspace IPv4 NAT (slirp-style) with DHCP,
  DNS, ICMP and host→guest port forwards, owned by the VMM process. Measured
  throughput is ~556–714 MiB/s. `socket_vmnet` mode is available for a real LAN
  address but needs its privileged daemon.
- **Per-VM egress policy.** `--net full|none|dev|llm|allow:<domains,cidrs,port:N>`
  filters DNS by name (denied names get `REFUSED`, allowed answers become
  allowed IPs for their TTL), blocks raw IPs, the host LAN and cloud metadata,
  and resets denied TCP/UDP with RST / ICMP. Policies change live
  (`flint net policy NAME …`), and every decision lands in a bounded audit log
  (`flint net log NAME`, `net.denied` events).
- **Docker inside a guest.** `docker:27-dind` boots, a plain `dockerd` starts in
  the guest, containers get the guest's userspace network, and images can be
  pulled from Docker Hub. Try `flint run -d --name docker docker:27-dind`, then
  `flint exec docker -- sh -c 'dockerd >/tmp/dockerd.log 2>&1 &'` and
  `flint exec docker -- docker run --rm hello-world`.

More: [docs/architecture.md](docs/architecture.md) ·
[docs/getting-started.md](docs/getting-started.md) ·
[docs/faq.md](docs/faq.md).

## Performance

Measured on an M1 Pro (8 cores, 16 GiB), macOS 27.2.1, flint kernel
`vmlinux-flint`, 512 MiB guests, with **no other VMs and 1-minute load 1.7–5.5**
(gated run; every section recorded its load). Full methodology, distributions
and the raw JSON are in [docs/benchmarks.md](docs/benchmarks.md) (2026-12-14,
`bench/results/2026-12-14.json`).

| Metric | Measured | Conditions |
|---|---|---|
| Cold boot | **122 ms** p50, 132 p90 (1 vCPU) · **151 ms** p50, 165 p90 (2 vCPU) | raw `flint-vmm` → agent pong, n=50 |
| Restore → guest reply | **18.9 ms** p50, 19.9 p90, 22.1 p99 | snapshot → agent pong, n=50 |
| Fork fan-out 1 / 8 / 16 / 32 | **18.5 / 37 / 72 / 115 ms** | raw VMM, all clones answered, 3 runs each |
| Fork 8 via CLI | **~110–130 ms** | `flint fork -n 8`, parallel restore |
| Density | **64 of 64 clones in 395.5 MiB** total (~6.1 MiB each) | 64 × 512 MiB guests at the cap |
| Idle VM CPU | 0.25% p50, 1.4% max per clone | CPU-time delta after restore |
| Snapshot | 37–100 ms | 2 vCPU, 512 MiB, sparse memory |
| Soak | 500 boots + 500 restores, **0 failures, 0 leftovers** | p50 150 ms boot / 18.3 ms restore |
| 4-vCPU soak | 200 sequential + 4×16 concurrent restores, **0 failures** | p50 18.4 ms; every clone pinged |
| Guest network throughput | **556–714 MiB/s** | userspace NAT, 50 MiB download |
| Guest network latency | **0.7 ms** per tiny GET | 100 sequential requests |
| `flint run alpine -- echo hi` | p50 **~200 ms** | CLI end to end, warm image, 1.0.0 |
| Exec round trip | 0.66 ms p50 | vsock |
| Agent ping | 0.24 ms p50 | vsock |

That is **0 failures across ~1,800 VM lifecycles** in the soak and 4-vCPU restore
runs. Known outliers are listed in [docs/benchmarks.md](docs/benchmarks.md): the
first restore after the snapshot's memory file leaves the page cache costs
0.2–1.2 s, and about one restore in 500 shows a ~1 s first reply (open item).

First-run experience on 1.0.0, measured end to end: `install.sh` **0.43 s**,
then `flint run alpine -- uname -a` **2.38 s** including the 1.57 s image pull;
the guest itself booted in 158 ms. Warm `flint run alpine -- echo hi` was
164–187 ms end to end in three consecutive runs.

## How flint compares

All of these are good tools; the difference is the shape of the abstraction and
where the snapshots come from.

| Tool | What it is | Where flint differs |
|---|---|---|
| **Docker Desktop** | Linux containers in one shared VM, with a polished GUI | flint gives each workload its own kernel and VM, with no container runtime in between — but you can run Docker inside a flint guest when you want containers. Docker is far more mature for building and sharing images. |
| **OrbStack** | Fast, polished containers and Linux VMs on macOS (closed source) | Similar speed goals. flint is Apache-2.0, VM-per-command, and treats snapshot/fork as first-class primitives rather than VM management features. |
| **Lima** | General-purpose Linux VMs with containerd/nerdctl, backs Colima | Lima boots in seconds and manages long-lived VMs. flint targets sub-second boot and millisecond-scale restore/fork, and is not a Kubernetes/container runtime wrapper. |
| **Tart** | macOS and Linux VMs on Virtualization.framework, popular for CI | Tart excels at macOS images and CI fleets. Virtualization.framework snapshots need an unlocked screen; flint's HVF snapshots work locked. |
| **Firecracker** | Production microVM monitor for Linux/KVM, the serverless workhorse | The closest architectural cousin. Firecracker does not run on macOS; flint brings the model to Hypervisor.framework and adds developer-facing CLI, images and forks. |
| **libkrun** | Embeddable library for lightweight VMs/containers on macOS and Linux | flint's HVF layer descends from libkrun. libkrun is a library for other runtimes; flint is a batteries-included runtime with a daemon, CLI, image store and snapshot format. |

## Status and limitations

flint 1.0 is usable today, with deliberate limits:

- **Apple silicon + macOS 15+.** No Intel Macs, no Linux host. The VMM uses the
  in-kernel GICv3 API added in macOS 15.
- **ARM64 Linux guests only.** x86-64 images do not run; there is no emulation.
- **Trusted workloads only.** The guest is not yet a security boundary against
  the host. Do not run untrusted code in flint.
- **Snapshots are limited to VMs with at most 2 vCPUs in 1.0.** A 4-vCPU VM is
  refused with a hint. The 4-vCPU restore soak passes (200 sequential + 4×16
  concurrent restores, zero failures), but the CLI guard stays for this release.
- **Userspace networking is IPv4-only.** Port forwards bind host loopback; there
  is no bridged LAN mode without `socket_vmnet`.
- **Restore outliers.** About one restore in 500 shows a ~1 s first reply
  (under investigation; medians are unaffected), and the first restore after
  the snapshot's memory file leaves the page cache takes 0.2–1.2 s.
- **Snapshots are host-specific.** They encode CPU and device state for a
  specific VMM build. There is no host fingerprint check yet, so restoring on
  another macOS build or chip is unsupported and untested. Snapshots are not a
  portable image format.
- **Fork semantics are honest but not magic.** Clones share clean memory
  copy-on-write and get fresh disk copies. Hostnames and some device state come
  from the snapshot; the agent reseeds clock/RNG and sets a distinct MAC.
- **Docker works, flint is not a container runtime.** Docker runs inside the
  guest with its own daemon; flint does not manage images, volumes or containers
  for you, and guest memory/disk limits still apply.
- **Single-user daemon.** `~/.flint/flintd.sock` is mode 0600, unix-socket only.
  No multi-user mode, no TCP listener, no Kubernetes integration.
- **Snapshots are full memory + disk images.** Dirty-tracked diff snapshots
  exist in the snapshot layer but are not exposed by the CLI.
- **The CLI is young.** See [docs/CLI.md](docs/CLI.md) known limits and
  [docs/dx-review.md](docs/dx-review.md).

## Documentation

- [Getting started](docs/getting-started.md)
- [Architecture](docs/architecture.md)
- [Snapshots and forks](docs/snapshots-and-forks.md)
- [CLI and daemon reference](docs/CLI.md)
- [Networking](docs/NETWORKING.md)
- [Benchmarks](docs/benchmarks.md)
- [Protocols](docs/PROTOCOL.md)
- [FAQ](docs/faq.md)
- [60-second demo script](docs/demo.md)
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
`tests/e2e-mac.sh` is the real end-to-end run.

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
