# FAQ

### Is flint a container runtime?

No. Every `flint run` boots a real Linux kernel in its own VM. There is no
container runtime, no shared Linux VM, no namespaces layer. `flint run alpine --
uname -a` prints `aarch64` because it is a kernel, not an emulated userland.

### Do I need Docker, Lima, Homebrew or sudo?

No. The installer puts three binaries and two guest assets under `~/.flint`.
VMs are started by your user; the only privileged interface is
Hypervisor.framework through the `com.apple.security.hypervisor` entitlement,
which ad-hoc signing grants locally. No kernel extension, no root daemon, no
`sudo`.

### Which Macs and macOS versions work?

Apple silicon (M1 or newer) and macOS 15 (Sequoia) or newer. macOS 15 added the
in-kernel GICv3 API flint uses for interrupts. Intel Macs and Linux hosts are
not supported: the VMM is Hypervisor.framework-specific.

### Why not use Virtualization.framework?

Its save/restore state is encrypted with Secure Enclave-managed key material and
needs an unlocked session. flint's snapshots must work on a headless CI Mac and
with the screen locked, so we write our own VMM state.
[Details](snapshots-and-forks.md).

### How fast is it, really?

On an M1 Pro: ~115 ms cold boot to guest init, ~6 ms snapshot restore, p50
28 ms from restore to a guest reply, 4 forked VMs in 124 ms. A CLI `flint run`
adds daemon and APFS clone work, typically reporting ~200–400 ms end to end
under load. These are testbed ranges, not guarantees; [README](../README.md) has
the exact numbers.

### Does it work with the screen locked?

Yes. Snapshots and restores do not depend on GUI session state or the Secure
Enclave. That is the point of owning the VMM.

### Can I run x86-64 images?

No. Guests are ARM64. `linux/arm64/v8` OCI images work; x86-64 images are
rejected (there is no emulation).

### Can I run arbitrary OCI images?

Yes, for `linux/arm64/v8`: flint resolves the manifest, flattens layers and
builds an ext4 root disk, preserving ownership, xattrs and the image config.
Pull first with `flint pull <image>`; `flint run` does not auto-pull yet.
Images that need a container runtime's namespaces or multiple system services
may need an init of their own.

### How much memory and how many CPUs can a VM have?

Defaults are 2 vCPUs and 512 MiB. `--cpus` is clamped to the host's cores (max
8), `--mem` accepts `512m`, `1g`, `2048`, up to 64 GiB. The daemon enforces a
total budget of 60% of host RAM by default (`FLINT_VM_BUDGET_MIB` or
`flint daemon config set vm_budget`). Forks share clean pages, so many clones
are much cheaper than their nominal memory.

### Is it secure enough for untrusted code?

Not yet. The guest is not a security boundary against the host in v0.1, and the
VMM has not been hardened or fuzzed to Firecracker's level. Run trusted
workloads. The daemon API is a 0600 unix socket owned by your user. Snapshot
files are plaintext and contain guest memory. See [SECURITY.md](../SECURITY.md).

### Does networking work without root?

Yes. The VMM includes a userspace NAT (slirp-style): outbound TCP/UDP/DNS/ICMP
and host→guest port forwarding (`-p 8080:80`), no sudo and no helper, on by
default (`--net user`). `socket_vmnet` mode exists for a real LAN address but
needs its privileged daemon.

### Does `flint run` pull images automatically?

Not yet. `flint pull alpine` first, then run it. The error message tells you
this. Auto-pull is on the list.

### Can I share folders with the host?

`flint cp SRC DST` copies single files between host and guest (`NAME:/path`).
There is no virtiofs/shared-folder mount yet. For a project directory, copy it
in or serve it over the network.

### Can I use it with Kubernetes or Docker Compose?

Not yet. flint exposes a local HTTP API and a Rust client; a Kubernetes CRI or
Compose provider is future work. Each VM is a long-lived machine, not a pod
sandbox.

### Are snapshots portable between Macs?

No. They encode CPU and device state for a specific VMM build and host. Moving
them to another macOS build or chip is unsupported (and untested). Treat them as
local checkpoints. Exporting a disk image is a separate, future feature.

### Does `flint fork` work today?

The VMM-level restore and copy-on-write memory sharing are measured and work.
In the current alpha integration build, the daemon's post-restore
`configure`/`sync` exchange with the guest agent can fail, leaving clones in the
`error` state. That is being fixed; see [dx-review.md](dx-review.md) for the
exact failure and status.

### Where do images, VMs and snapshots live?

Under `~/.flint` (`FLINT_DATA_DIR` overrides): `images/`, `vms/<id>/`,
`state.db`, `logs/`. Uninstalling the binaries leaves that state in place; `rm
-rf ~/.flint` removes everything.

### How do I upgrade?

Re-run the installer. It replaces `bin/` and `share/flint/` and keeps state. Pin
a version with `--version`.

### Why "flint"?

A flint is small, sharp and starts a spark. Also, `flint` is short enough to
type.

### How can I contribute?

See [CONTRIBUTING.md](../CONTRIBUTING.md). We use the DCO: `git commit -s`.
