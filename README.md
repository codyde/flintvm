# flintvm

**Linux microVMs on Apple silicon, fast enough to feel local.**

flintvm runs real ARM64 Linux virtual machines on your Mac — not containers in a
shared Linux VM — with Firecracker-class boot times, millisecond-scale snapshot
restores, and copy-on-write forks. `flintvm run alpine` should feel like
`docker run`, except `uname -a` says `aarch64 Linux` and the VM is yours.

> **Status: 0.4.1.** Apple silicon and macOS 15+ only. Built for
> trusted workloads — there is no security boundary between guest and Mac yet.
> See [Status and limitations](#status-and-limitations).

> **flint is now flintvm.** From 0.2.0 the commands are `flintvm`, `flintvmd`
> and `flintvm-vmm`, and data lives in `~/.flintvm`. Upgrading moves an existing
> `~/.flint` over automatically, and the old names keep working until 0.4.1. See
> [Migrating from 0.1](CHANGELOG.md#migrating-from-01).

The VMM builds directly on [ignition](https://github.com/vadika/ignition) by
Vadim Likholetov and [libkrun](https://github.com/containers/libkrun).
See [Acknowledgements](#acknowledgements) for the code lineage and [third-party
notices](THIRD_PARTY.md) for license and source details.

## Why

Containers are great until you need a kernel of your own, a different init, a
real IP stack, or reproducible state. Full VMs traditionally cost seconds of
boot and gigabytes of disk. flintvm closes the gap:

- **Cold boot p50 122 ms (1 vCPU) / 151 ms (2 vCPU)** to guest init, measured
  on the raw VMM with a 512 MiB guest; snapshots take 37–100 ms.
- **Restore → guest reply 18.9 ms p50** (19.9 ms p90, n=50), and a fork fan-out
  of 8 / 16 / 32 clones in 37 / 72 / 115 ms at the VMM; `flintvm fork -n 8`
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
- **Agent workspaces.** Persistent microVMs with a repo under `/work`, warm
  snapshot stop/resume (~20–50 ms), parallel forks, managed secrets, ports,
  idle auto-pause, GC, git diff/pull, an MCP server, and a built-in `agent`
  image (Ubuntu 24.04 + git, Python/uv, Node/pnpm, Go, Docker CLI and coding
  agent CLIs) built on first use.
- **Live host mounts.** virtio-fs shares bring a Mac directory into the guest
  (read-write or read-only) with changes visible on both sides and state
  surviving snapshot restore.
- **Egress policy.** Per-VM network allowlists with `dev`/`llm` presets, DNS
  name filtering and an audit log.
- **`docker run -d` services.** `flintvm run -d IMAGE` runs the OCI ENTRYPOINT+CMD
  as a supervised main service (Env, WorkingDir, User, StopSignal, logs via
  `flintvm logs`, status/exit code in `flintvm inspect`), with `--entrypoint`,
  trailing-arg overrides, `--no-cmd` and `--restart`; snapshots and forks
  restore the service running.

## Ten-second demo

```console
$ flintvm run alpine -- uname -a
image alpine is not local; pulling it
...
done: image ready in 1567 ms
✓ brave-ibex  alpine:latest · 2 vCPU · 512 MiB · net user  booted in 158 ms
Linux brave-ibex 6.18.67-flint #1 SMP 2024-01-01 00:00:00 UTC aarch64 Linux
brave-ibex removed in the background · total 1.76 s

$ flintvm run -d --name app alpine
✓ app  alpine:latest · 2 vCPU · 512 MiB · net user  booted in 148 ms
app

$ flintvm snapshot app --name clean
✓ app  snapshot clean saved in 140 ms · 2.50 GiB logical

$ flintvm fork clean -n 8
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

Real output from the 0.2.0 build on an M1 Pro / macOS 27.2.1 (shared testbed).
The official benchmark run — cold boot p50 122 ms (1 vCPU) / 146 ms (2 vCPU),
`flintvm run alpine -- echo hi` p50 ~200 ms, fork 8 ~110–130 ms, 64 idle clones
in 393 MiB, 714 MiB/s network — is in [docs/benchmarks.md](docs/benchmarks.md).
Host load moves these numbers; the first run includes the image pull.

## Install

macOS 15 (Sequoia) or newer on Apple silicon. The installer is a shell script;
no sudo and no Homebrew required:

```sh
curl -fsSL https://flintvm.buildwithcode.io/install.sh | sh
```

It checks your Mac, downloads the [latest GitHub release](https://github.com/codyde/flintvm/releases/latest), verifies its SHA-256,
installs into `~/.flintvm` (binaries in `~/.flintvm/bin`, guest assets in
`~/.flintvm/share/flintvm`), and includes the ext4 tools. For zsh, bash or fish it
announces and adds a PATH entry for new terminals. Paste its final line to
run `flintvm doctor` in this one. Pass `sh -s -- --no-modify-path` to opt out.
To install elsewhere:

```sh
curl -fsSL https://flintvm.buildwithcode.io/install.sh | sh -s -- --prefix /opt/homebrew
```

A Homebrew formula is prepared under `packaging/homebrew/flintvm.rb` for the
`codyde/homebrew-flint` tap. Until the tap is published, the installer is the
supported path.

Upgrading from flint 0.1: run the installer again. It installs into
`~/.flintvm`, moves your VMs, snapshots, workspaces and images over from
`~/.flint` (stop running VMs first with `flint stop --all`), and points the PATH
line it added before at `~/.flintvm/bin`.

### Build from source

For direct Cargo builds, install e2fsprogs or run
`bash scripts/build-e2fsprogs.sh target/share/flintvm` on the Mac.

```sh
git clone https://github.com/codyde/flintvm
cd flintvm

# guest agent (static aarch64-musl, reproducible)
crates/flint-agent/scripts/build-agent.sh

# host binaries
cargo build --release -p flint -p flintd -p flint-vmm-bin
codesign -s - -f --entitlements flint.entitlements target/release/flintvm-vmm

# the pinned guest kernel (Linux build host), or a prebuilt arm64 Image
images/kernel/build.sh
```

The release tarball has this layout:

```
flintvm-<version>-darwin-arm64/
  bin/{flintvm,flintvmd,flintvm-vmm}
  bin/{flint,flintd,flint-vmm}       0.1 names until 0.4.1 (shim, symlinks)
  share/flintvm/{vmlinux,flint-agent,Flintfile,presets.json}
  share/flintvm/{mke2fs,debugfs,mke2fs.conf,e2fsprogs-NOTICE}
  share/flintvm/{e2fsprogs-*.tar.xz,build-e2fsprogs.sh}
  LICENSE  NOTICE  README.md
```

`flintvm` finds `flintvmd` and `flintvm-vmm` next to itself and guest assets at
`<exe>/../share/flintvm` (or `$FLINTVM_ASSETS`), falling back to
`~/.flintvm/assets`. That directory also ships the bundled agent `Flintfile` and
the network policy presets (`presets.json`; both also have embedded fallbacks).
Images are pulled from OCI registries at runtime and cached in
`~/.flintvm/images`. The separate GPL-2.0 ext4 programs ship with their
corresponding source and build script; see [NOTICE](NOTICE).

## Quickstart

```sh
flintvm doctor                       # every prerequisite, with a fix for each
flintvm run                          # boot the default image, open a shell
flintvm run alpine -- uname -a       # run a command, exit with its status
flintvm run --name web -p 8080:80 nginx
flintvm run -d --name web alpine     # boot in the background (shell CMD = no service)
flintvm run -d --name pg -e POSTGRES_PASSWORD=flintvm postgres:17-alpine  # ENTRYPOINT+CMD as a service
flintvm exec pg -- psql -U postgres -tAc 'select version()'   # psql via exec
flintvm logs pg --tail 20             # service stdout/stderr on the console log
flintvm run --net dev -- pip install requests   # egress allowlist (registries, git)
flintvm run --net none -- ip addr    # no egress at all; forwards still work
flintvm ls                           # NAME STATE IMAGE CPUS MEM PORTS AGE ID
flintvm exec web -- cat /etc/os-release
flintvm shell web                    # interactive PTY; Ctrl-] detaches
flintvm connect web 5252             # raw guest vsock (agent); Ctrl-] detaches
flintvm logs web --tail 20           # the guest console
flintvm cp ./src web:/srv/src        # files and directories

flintvm snapshot web --name clean    # ≤4 vCPU VMs (see limits)
flintvm fork clean -n 8              # 8 running clones, parallel restore
flintvm snapshots ls
flintvm stop web && flintvm rm web

# Agent workspaces (persistent microVMs for coding agents)
flintvm pull agent                                        # optional prewarm (~2–3 min, ~3 GB once)
flintvm workspace create demo --image agent --repo .      # clone mode: isolated /work copy
flintvm workspace exec demo -- sh -c 'cd /work && git status'
flintvm workspace fork demo --clone-name trial
flintvm workspace exec trial -- sh -c 'cd /work && echo hello > flint-example.txt'
flintvm workspace diff trial && flintvm workspace pull trial --branch attempt-1
flintvm rm -f trial                                       # the fork is a VM
flintvm workspace stop demo && flintvm workspace start demo # warm snapshot / ~ms resume
flintvm workspace create web --image agent --mount .:/work  # live edit via virtio-fs
flintvm workspace secrets set demo ANTHROPIC_API_KEY=…    # 0600, delivered over vsock
flintvm mcp                                               # stdio MCP server for agents
flintvm build -f Flintfile -t myimage                     # build an image in a throwaway VM
flintvm net policy web dev                                # egress allowlist at runtime
```

`flintvm run` auto-pulls a missing image (progress on stderr; `-q` silences it).
Every read command accepts `--json`; `ls --filter label=k=v` filters by label.
`flintvm --help` and `flintvm <command> --help` are the reference;
[docs/CLI.md](docs/CLI.md) has the long version.

Environment overrides: `FLINTVM_DATA_DIR`, `FLINTVM_SOCKET`, `FLINTVM_KERNEL`,
`FLINTVM_AGENT`, `FLINTVM_ASSETS`, `FLINTVM_VMM`, `FLINTVM_NET`,
`FLINTVM_VM_BUDGET_MIB`, `FLINTVM_NET_PRESETS`. The daemon also reads `~/.flintvm/config.json`
(`flintvm daemon config set kernel …`).

## How it works

```
flintvm (CLI) ──HTTP/JSON over ~/.flintvm/flintvmd.sock──▶ flintvmd (daemon)
                                                       │ SQLite state, image store,
                                                       │ VM lifecycle, snapshots, events
                                                       ▼
                             one flintvm-vmm process per VM (HVF: one VM per process)
                               ├─ control socket: pause, resume, snapshot, stop, info
                               ├─ vsock UDS (Firecracker hybrid-vsock, both directions)
                               ├─ console + vmm logs
                               └─ Hypervisor.framework: vCPUs, in-kernel GICv3,
                                  virtio-mmio blk/net/vsock/rng/balloon
                                                       ▼
                             guest: Linux 6.18.67-flint + flint-agent (vsock 5252)
```

- **Our HVF runtime extends ignition.** flintvm's VMM is built on Vadim
  Likholetov's [ignition](https://github.com/vadika/ignition) (commit
  `0282ea0f317e6fc8992acc330af797d857422888`), including ignition's
  libkrun-derived Hypervisor.framework backend: `crates/arch`, `crates/hvf`,
  `crates/devices`, `crates/vmm`, `crates/vmnet`, `crates/sandbox` and the
  launcher in `crates/flint-vmm` originate there and are modified and extended
  by flintvm (CLI/daemon integration, user-space networking, virtio-fs mounts,
  guest agent, snapshot/restore fixes and more). We do not use
  Virtualization.framework, because its save files are encrypted with a key
  held by the Secure Enclave and cannot be restored while the screen is locked.
  See [docs/snapshots-and-forks.md](docs/snapshots-and-forks.md) and
  [NOTICE](NOTICE).
- **One process per VM.** HVF allows one VM per process, so `flintvm-vmm` owns a
  VM, its memory and devices. `flintvmd` supervises them and exposes a unix-socket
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
  keeps your Mac's `localhost` closed unless you add `host:PORT`,
  and resets denied TCP/UDP with RST / ICMP. Policies change live
  (`flintvm net policy NAME …`), and every decision lands in a bounded audit log
  (`flintvm net log NAME`, `net.denied` events).
- **Docker inside a guest.** `docker:27-dind` boots, a plain `dockerd` starts in
  the guest, containers get the guest's userspace network, and images can be
  pulled from Docker Hub. Try `flintvm run -d --name docker docker:27-dind`, then
  `flintvm exec docker -- sh -c 'dockerd >/tmp/dockerd.log 2>&1 &'` and
  `flintvm exec docker -- docker run --rm hello-world`.

More: [docs/architecture.md](docs/architecture.md) ·
[docs/getting-started.md](docs/getting-started.md) ·
[docs/faq.md](docs/faq.md).

## Performance

Measured on an M1 Pro (8 cores, 16 GiB), macOS 27.2.1, flintvm kernel
`vmlinux-flint`, 512 MiB guests, with **no other VMs and 1-minute load 1.7–5.5**
(gated run; every section recorded its load). Full methodology, distributions
and the raw JSON are in [docs/benchmarks.md](docs/benchmarks.md) (2026-12-14,
`bench/results/2026-12-14.json`).

| Metric | Measured | Conditions |
|---|---|---|
| Cold boot | **122 ms** p50, 132 p90 (1 vCPU) · **151 ms** p50, 165 p90 (2 vCPU) | raw `flintvm-vmm` → agent pong, n=50 |
| Restore → guest reply | **18.9 ms** p50, 19.9 p90, 22.1 p99 | snapshot → agent pong, n=50 |
| Fork fan-out 1 / 8 / 16 / 32 | **18.5 / 37 / 72 / 115 ms** | raw VMM, all clones answered, 3 runs each |
| Fork 8 via CLI | **~110–130 ms** | `flintvm fork -n 8`, parallel restore |
| Density | **64 of 64 clones in 395.5 MiB** total (~6.1 MiB each) | 64 × 512 MiB guests at the cap |
| Idle VM CPU | 0.25% p50, 1.4% max per clone | CPU-time delta after restore |
| Snapshot | 37–100 ms | 2 vCPU, 512 MiB, sparse memory |
| Soak | 500 boots + 500 restores, **0 failures, 0 leftovers** | p50 150 ms boot / 18.3 ms restore |
| 4-vCPU soak | 200 sequential + 4×16 concurrent restores, **0 failures** | p50 18.4 ms; every clone pinged |
| Guest network throughput | **556–714 MiB/s** | userspace NAT, 50 MiB download |
| Guest network latency | **0.7 ms** per tiny GET | 100 sequential requests |
| `flintvm run alpine -- echo hi` | p50 **~200 ms** | CLI end to end, warm image, 0.2.0 |
| Exec round trip | 0.66 ms p50 | vsock |
| Agent ping | 0.24 ms p50 | vsock |

That is **0 failures across ~1,800 VM lifecycles** in the soak and 4-vCPU restore
runs. With snapshot files evicted from the page cache by the rootless `msync`
method in [docs/benchmarks.md](docs/benchmarks.md), parallel extent prefetch cuts
restore from 49–53 ms to **25–34 ms p50** (warm 18–19 ms; measured with idle
foreign VMMs present; not gate-quality); about one restore in 500 still shows a
~1 s first reply (open item). An older 0.2–1.2 s soak-warmup caveat has not been
re-measured with prefetch.

First-run experience on 0.2.0, measured end to end: `install.sh` **0.43 s**,
then `flintvm run alpine -- uname -a` **2.38 s** including the 1.57 s image pull;
the guest itself booted in 158 ms. Warm `flintvm run alpine -- echo hi` was
164–187 ms end to end in three consecutive runs.

Workspace and host-share numbers (measured on the M1 Pro; details in
[docs/workspaces.md](docs/workspaces.md) and [docs/virtio-fs.md](docs/virtio-fs.md)):
warm workspace resume 26–50 ms, 4 workspace forks in 158 ms (secrets cleared),
2,000 serial file creates 532 ms on a live virtio-fs mount vs 27 ms in clone
mode, large sequential virtio-fs I/O 1–2 GiB/s write+fsync and 5+ GiB/s read;
the built-in `agent` image builds on first use in ~2m10s–2m44s and is 12 GiB
sparse (~3.0 GB allocated).

## How flintvm compares

All of these are good tools; the difference is the shape of the abstraction and
where the snapshots come from.

| Tool | What it is | Where flintvm differs |
|---|---|---|
| **Docker Desktop** | Linux containers in one shared VM, with a polished GUI | flintvm gives each workload its own kernel and VM, with no container runtime in between — but you can run Docker inside a flintvm guest when you want containers. Docker is far more mature for building and sharing images. |
| **OrbStack** | Fast, polished containers and Linux VMs on macOS (closed source) | Similar speed goals. flintvm is Apache-2.0, VM-per-command, and treats snapshot/fork as first-class primitives rather than VM management features. |
| **Lima** | General-purpose Linux VMs with containerd/nerdctl, backs Colima | Lima boots in seconds and manages long-lived VMs. flintvm targets sub-second boot and millisecond-scale restore/fork, and is not a Kubernetes/container runtime wrapper. |
| **Tart** | macOS and Linux VMs on Virtualization.framework, popular for CI | Tart excels at macOS images and CI fleets. Virtualization.framework snapshots need an unlocked screen; flintvm's HVF snapshots work locked. |
| **Firecracker** | Production microVM monitor for Linux/KVM, the serverless workhorse | The closest architectural cousin. Firecracker does not run on macOS; flintvm brings the model to Hypervisor.framework and adds developer-facing CLI, images and forks. |
| **libkrun** | Embeddable library for lightweight VMs/containers on macOS and Linux | flintvm's HVF layer descends from libkrun. libkrun is a library for other runtimes; flintvm is a batteries-included runtime with a daemon, CLI, image store and snapshot format. |

## Status and limitations

flintvm 0.1 is usable today, with deliberate limits:

- **Apple silicon + macOS 15+.** No Intel Macs, no Linux host. The VMM uses the
  in-kernel GICv3 API added in macOS 15.
- **ARM64 Linux guests only.** x86-64 images do not run; there is no emulation.
- **Trusted workloads only.** The guest is not yet a security boundary against
  the host. Do not run untrusted code in flintvm.
- **Snapshots are limited to VMs with at most 4 vCPUs.** A 5+-vCPU VM is
  refused with a hint; workspaces inherit the same limit because warm stop and
  fork use snapshots. 1–4 vCPU snapshots, restores, forks and warm stops are
  stress-tested on the M1 Pro including busy/idle capture and offline (PSCI
  CPU_OFF) cores.
- **Userspace networking is IPv4-only.** Port forwards bind host loopback; there
  is no bridged LAN mode without `socket_vmnet`. Egress policy (`--net dev|llm|
  allow:…`) filters domains/CIDRs/ports; host LAN, link-local and cloud-metadata
  ranges are blocked even in `full` unless explicitly allowed.
- **Live virtio-fs mounts trade metadata speed for immediacy.** 2,000 serial
  file creates take 532 ms on a live mount vs 27 ms in clone mode; use clone
  mode (`--repo`) or a cache mount for `node_modules`/build caches. Writable
  shares refuse forks unless `--allow-shared-writes`; read-only shares fork
  freely.
- **The built-in `agent` image builds on first use** (~2–3 min, needs network)
  and is cached as `agent`; it contains the CLIs (Claude Code, Codex, opencode)
  but no credentials — supply keys via workspace secrets.
- **Workspace secrets** live in a 0600 file outside the VM disk, are delivered
  over vsock and mirrored in `/run/secrets`; snapshots clear them, but snapshots
  themselves are plaintext at rest.
- **Restore outliers.** About one restore in 500 shows a ~1 s first reply
  (under investigation; medians are unaffected). With snapshot files evicted,
  sparse-extent prefetch brings a cold 512 MiB–2 GiB restore to 25–34 ms p50
  (warm 18–19 ms; measured with idle foreign VMMs present; not gate-quality; see
  [docs/benchmarks.md](docs/benchmarks.md)). The older 0.2–1.2 s
  soak-warmup/first-restore caveat has not been re-measured with prefetch.
- **Snapshots are host-specific.** They encode CPU and device state for a
  specific VMM build. There is no host fingerprint check yet, so restoring on
  another macOS build or chip is unsupported and untested. Snapshots are not a
  portable image format.
- **Fork semantics are honest but not magic.** Clones share clean memory
  copy-on-write and get fresh disk copies. Hostnames and some device state come
  from the snapshot; the agent reseeds clock/RNG and sets a distinct MAC.
- **Docker works, flintvm is not a container runtime.** Docker runs inside the
  guest with its own daemon; flintvm does not manage images, volumes or containers
  for you, and guest memory/disk limits still apply.
- **Single-user daemon.** `~/.flintvm/flintvmd.sock` is mode 0600, unix-socket only.
  No multi-user mode, no TCP listener, no Kubernetes integration.
- **Snapshots are full memory + disk images.** Dirty-tracked diff snapshots
  exist in the snapshot layer but are not exposed by the CLI.
- **The CLI is young.** See [docs/CLI.md](docs/CLI.md) known limits and
  [docs/dx-review.md](docs/dx-review.md).

## Documentation

- [Getting started](docs/getting-started.md)
- [Architecture](docs/architecture.md)
- [Snapshots and forks](docs/snapshots-and-forks.md)
- [Agent workspaces](docs/workspaces.md)
- [Host directory sharing (virtio-fs)](docs/virtio-fs.md)
- [CLI and daemon reference](docs/CLI.md)
- [Networking and egress policy](docs/NETWORKING.md)
- [Benchmarks](docs/benchmarks.md)
- [Protocols](docs/PROTOCOL.md)
- [FAQ](docs/faq.md)
- [60-second demo script](docs/demo.md)
- [License audit](docs/license-audit.md) · [Third-party components](THIRD_PARTY.md) · [Releasing](docs/RELEASING.md)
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

flintvm stands on a lot of shoulders, and much of its VMM is inherited rather
than invented:

- **[ignition](https://github.com/vadika/ignition)** (commit
  `0282ea0f317e6fc8992acc330af797d857422888`, Copyright 2026 Vadim Likholetov,
  Apache-2.0) — the HVF-native VMM flintvm's VMM crates derive from. Most of the
  code in `crates/arch`, `crates/hvf`, `crates/devices`, `crates/vmm`,
  `crates/vmnet`, `crates/sandbox` and the `flintvm-vmm` launcher originates in
  ignition; flintvm modifies and extends it and adds the CLI, daemon, images,
  guest agent, workspaces, MCP server and network stack.
- **[libkrun](https://github.com/containers/libkrun)** (commit
  `5b6dc943c3534649b98721cbf9ce241280d817b0`, Copyright the libkrun authors,
  Apache-2.0) — ignition's HVF backend is lifted from libkrun, and the
  virtio-fs device and macOS passthrough FUSE server in
  `crates/devices/src/virtio/fs` are ported from it. The FUSE code underneath
  comes from **[crosvm](https://github.com/google/crosvm)** (Copyright 2019 The
  Chromium OS Authors, BSD-3-Clause; full text in
  [third_party/licenses/crosvm-LICENSE.txt](third_party/licenses/crosvm-LICENSE.txt)).
- **[AWS Firecracker](https://github.com/firecracker-microvm/firecracker)**
  (Copyright Amazon.com, Inc. or its affiliates, Apache-2.0) — the microVM
  model, the hybrid-vsock UDS protocol, and the base for the guest kernel
  config (`microvm-kernel-ci-aarch64-6.1.config`).
- **[rust-vmm](https://github.com/rust-vmm)** — `vm-fdt`, `vm-superio` and the
  virtio/vhost building blocks.
- **[smoltcp](https://github.com/smoltcp-rs/smoltcp)** (0BSD) — the TCP/IP
  stack inside flintvm's user-space gateway.
- **[e2fsprogs](https://e2fsprogs.sourceforge.net/)** (GPL-2.0 with library
  exceptions) — the bundled `mke2fs` and `debugfs`.
- **The Linux kernel** (GPL-2.0) and the **Alpine** project, whose work makes
  the guest side boring.

Full component-by-component licenses, source links and corresponding-source
locations are in [THIRD_PARTY.md](THIRD_PARTY.md), [NOTICE](NOTICE),
[docs/license-audit.md](docs/license-audit.md) and `flintvm licenses`.

## License

Apache-2.0. See [LICENSE](LICENSE).
