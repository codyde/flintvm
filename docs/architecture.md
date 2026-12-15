# Architecture

flintvm is a microVM runtime for Apple silicon. It boots real ARM64 Linux kernels
on Hypervisor.framework, exposes a small local API, and makes snapshots and
forks first-class operations. This page describes the moving parts and the
interfaces between them; [PROTOCOL.md](PROTOCOL.md) is the wire contract.

## Design principles

1. **DX first.** Every capability has a CLI path discoverable from `--help`, a
   clear error with a next step, and a runnable docs example.
2. **Own the VMM.** flintvm drives Hypervisor.framework directly. It does not use
   Virtualization.framework, whose saved state is tied to the Secure Enclave and
   an unlocked session (see [snapshots-and-forks.md](snapshots-and-forks.md)).
3. **Measured claims.** Numbers come from the M1 Pro testbed and are ranges, not
   best cases.
4. **Small, reviewable changes.** The runtime is a Cargo workspace of focused
   crates with tests that run on any host where possible.

## Process model

```
flintvm (CLI) ──HTTP/JSON over ~/.flintvm/flintvmd.sock──▶ flintvmd (daemon)
                                                       │ SQLite state, image store,
                                                       │ lifecycle, snapshots, events
                                                       ▼
                             one flintvm-vmm process per VM (HVF: one VM per process)
                               ├─ control socket: pause, resume, snapshot, stop, info
                               ├─ vsock UDS (Firecracker hybrid-vsock, both directions)
                               ├─ console log
                               └─ Hypervisor.framework: vCPUs, in-kernel GICv3,
                                  virtio-mmio blk/net/vsock/rng/balloon
                                                       ▼
                             guest: Linux 6.x arm64 + flint-agent (vsock port 5252)
```

Three host binaries:

| Binary | Role |
|---|---|
| `flintvm` | The CLI. Human output by default, `--json` on read commands, auto-starts `flintvmd`. |
| `flintvmd` | Long-lived daemon. Owns VM records, the image store, the event stream and the unix-socket API. Starts/stops `flintvm-vmm` processes. |
| `flintvm-vmm` | One process per VM. Loads the kernel, builds the device tree, runs vCPUs, serves the control and vsock sockets, writes snapshots. Signed with `com.apple.security.hypervisor`. |

A VM is a `flintvm-vmm` process; killing the process is the last-resort stop. The
daemon reconciles state on startup and sweeps orphaned VMMs.

## Crates

| Crate | Purpose |
|---|---|
| `crates/hvf`, `arch`, `devices`, `vmm` | HVF core, imported from ignition (Apache-2.0; HVF layer derived from libkrun). vCPU run loop, in-kernel GICv3, virtio-mmio devices, FDT, snapshot machinery. |
| `crates/flint-vmm` | The per-VM binary (`package flint-vmm-bin`): CLI, device manager, console, control socket, vsock bridge, snapshot/restore, display. |
| `crates/flint-agent` | Guest agent, static aarch64-musl. PID 1: mounts, networking, exec/PTY, files, clock/RNG reseed, readiness. Separate workspace because it cross-compiles. |
| `crates/flint-proto` | Shared host/guest wire types and frame helpers (OS-independent). |
| `crates/flint-agent-client` | Host-side client for the Firecracker hybrid-vsock protocol, plus a CLI for debugging. |
| `crates/flint-image` | OCI image → bootable arm64 ext4 root disk: manifest resolution, resumable layer download, whiteout-aware flattening, ext4 build, APFS clone. |
| `crates/flint-net` | Userspace NAT gateway (slirp-style) and DHCP server for zero-config guest networking. |
| `crates/flint-api` | Serde types for the daemon API and CLI-facing models. |
| `crates/flint-client` | Rust client for `flintvmd` (used by the CLI; public for third parties). |
| `crates/flintd` | Daemon: API server, SQLite store, lifecycle, snapshots/forks, events, fake backend for tests. |
| `crates/flint` | CLI: run/exec/shell/connect/cp/ls/snapshot/fork/images/logs/doctor/daemon, labels and JSON. |
| `crates/vmnet`, `sandbox` | Optional socket_vmnet integration and the VMM's seatbelt sandbox profile. |

`images/kernel` holds the pinned guest kernel config and build script.

## Boot path

1. `flintvmd` resolves an image (kernel + ext4 root disk) and clones the disk with
   `clonefile(2)` so each VM starts from the same immutable base.
2. It spawns `flintvm-vmm` with `--mem`, `--smp`, `--store`, `--name`,
   `--append`, `--control-sock`, `--vsock-uds`, and the kernel/rootfs paths.
3. `flintvm-vmm` maps the kernel `Image`, lays out guest RAM, builds the FDT
   (GICv3, PL031 RTC, 16550 UART, virtio-mmio devices), creates the in-kernel
   GIC, and starts the vCPUs.
4. The kernel mounts the ext4 root and runs `/sbin/flint-init` (the agent).
5. The agent mounts `/proc`, `/sys`, `/dev`, sets the hostname and networking
   from `flint.*` kernel arguments, then listens on vsock port 5252 and prints
   `FLINT_AGENT_READY` to the console.
6. `flintvmd` treats a successful agent `ping` as the authoritative readiness
   signal (the console marker is a fast path) and records the boot time.

The VMM's diagnostics go to the per-VM `console.log`; the guest console is
interleaved there too.

## Snapshots and forks

A snapshot is a directory of plain files:

```
snapshots/<name>/
  vmstate.json     magic/version, vCPU state (one checkpoint per core), devices
  memory.bin       guest RAM (or packed dirty pages for a diff layer)
  gic.bin          GIC distributor/redistributor state
  disk.img         APFS clone of the VM's disk
  manifest.json    name, size, vCPUs, type (full/diff), parent
```

Writes are staged in `<name>.tmp` and renamed into place, so an interrupted
snapshot never leaves a half-written directory. Restore maps `memory.bin` with
`MAP_PRIVATE`, which is what makes forks share clean pages. Diff layers store
only dirty pages (`dirty.idx` + packed pages) against an immutable parent.
Restore emits a vsock transport reset so each clone starts with a clean agent
connection. Snapshots, forks and warm stop support VMs with at most 4 vCPUs; more are refused.
Details and the numbers are in
[snapshots-and-forks.md](snapshots-and-forks.md).

The VMM control socket (line-delimited JSON) exposes `info`, `pause`, `resume`,
`snapshot`, `stop`; `flintvmd` also supports checkpoint-style operations. See
[PROTOCOL.md](PROTOCOL.md) §3.

## Daemon and CLI

`flintvmd` serves HTTP/1.1 + JSON on `~/.flintvm/flintvmd.sock`:

```
GET  /v1/info
GET/POST /v1/vms              GET/PATCH/DELETE /v1/vms/{key}
POST /v1/vms/{key}/start|stop|pause|resume
POST /v1/vms/{key}/exec       (NDJSON stream)
GET  /v1/vms/{key}/shell      (HTTP upgrade to a raw stream)
GET  /v1/vms/{key}/logs       DELETE/GET files
POST /v1/vms/{key}/snapshots  POST /v1/vms/{key}/fork
GET  /v1/snapshots            GET /v1/images
GET  /v1/events               (SSE)
POST /v1/shutdown
```

Errors are `{"error", "code", "hint"}` with a 4xx/5xx status; the CLI prints the
error and hint on two lines and exits non-zero. State (VMs, snapshots, images)
lives in `~/.flintvm/state.db` (SQLite). The daemon is single-user and unix-socket
only; it binds 0600 and has no TCP listener yet.

The CLI uses `flint-client`, which is a public crate: other tools (and tests)
can drive the same API without shelling out.

## Guest agent protocol

Length-prefixed JSON frames on vsock port 5252, one operation per connection:
`ping`, `exec` (pipe or PTY, with stdin/resize/signal frames), `read_file`,
`write_file`, `sync` (clock + RNG after restore), `configure`, `shutdown`.
Maximum frame is 1 MiB; binary data is base64. The full contract, including
error codes and PID 1 duties, is [PROTOCOL.md](PROTOCOL.md) §1.

Host→guest vsock uses Firecracker's hybrid-vsock UDS protocol (`CONNECT <port>`
/ `OK <port>`), so Firecracker tooling speaks it unchanged.

## Images

`flint-image` resolves a reference to a `linux/arm64/v8` manifest, downloads
layer blobs by digest (resumable), flattens them in order with OCI whiteouts,
injects `/sbin/flint-agent` (and the `/sbin/flint-init` alias), then builds a
sparse ext4 image with `mke2fs -d` and `debugfs` fixups — no `sudo`, no Linux
VM, no container runtime. The result is immutable and cloned per VM.

The image config (entrypoint, cmd, env, workdir, user) is stored in
`meta.json` so `flintvm run <image>` can reproduce the image's default command.

## Networking

The VMM embeds a userspace IPv4 NAT in a thread next to virtio-net. The guest
sees a normal Ethernet NIC at `10.0.2.15/24`, gateway/DNS at
`10.0.2.2`/`10.0.2.3`, and host ports are forwarded to guest ports. Because it
is ordinary host sockets owned by the VMM, there is no root daemon, no vmnet
entitlement, and no network-extension. A DHCP server covers images that ignore
the kernel cmdline. Measured throughput is ~556–714 MiB/s. `socket_vmnet` mode
exists for users who want a real LAN address and are willing to install its
privileged daemon; IPv6 is not implemented in the userspace stack.

Because the guest kernel has cgroup v2, overlayfs and nftables NAT, a stock
`docker:27-dind` image can run a plain `dockerd` inside a flintvm VM; Docker then
uses the guest's userspace network.

## Testing

- Unit tests for the HVF core, devices, snapshot format, image flattening, API
  and CLI run on any host where they compile. The daemon and CLI have a fake
  backend (`FLINTVM_FAKE_VMM=1`) so lifecycle and DX tests need no HVF.
- Real boot/exec/snapshot/fork tests need Apple silicon and run on a self-hosted
  Mac. GitHub's hosted macOS runners are VMs without nested virtualization, so
  they cannot use Hypervisor.framework.
- `tests/e2e-mac.sh` is the real end-to-end suite against a signed `flintvm-vmm`
  and an installed or freshly built CLI: pull, run, exec, cp, labels, snapshot,
  fork, connect/ping, images import and cleanup. `crates/flint-agent/scripts/e2e.sh`
  additionally exercises every agent op over vsock, including a 5 MiB file
  round trip.
- CI runs fmt/clippy/pure-crate tests on Linux, builds and tests on macOS arm64,
  and gates VM tests behind the `hvf` runner label.

## Versioning and compatibility

The daemon API is v1, the agent protocol is v1, and snapshots carry
`ignition-snapshot-v3` with a version check. Snapshot restore rejects unknown
versions instead of guessing. At the moment snapshots are host- and
VMM-build-specific; a host fingerprint check is planned but not yet enforced, so
do not move snapshots between macOS versions or chips and expect them to work.

## Provenance

flintvm's VMM is derived from [ignition](https://github.com/vadika/ignition); the
HVF layer descends from [libkrun](https://github.com/containers/libkrun). Both
are Apache-2.0 and attributed in [NOTICE](../NOTICE). The hybrid-vsock protocol
and the microVM model follow [Firecracker](https://github.com/firecracker-microvm/firecracker);
virtio device structure follows rust-vmm.
