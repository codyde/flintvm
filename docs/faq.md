# FAQ

### Is flintvm a container runtime?

No. Every `flintvm run` boots a real Linux kernel in its own VM. There is no
container runtime, no shared Linux VM, no namespaces layer. `flintvm run alpine --
uname -a` prints `aarch64` because it is a kernel, not an emulated userland.

### Do I need Docker, Lima, Homebrew or sudo?

No. The installer puts three binaries and two guest assets under `~/.flintvm`.
VMs are started by your user; the only privileged interface is
Hypervisor.framework through the `com.apple.security.hypervisor` entitlement,
which ad-hoc signing grants locally. No kernel extension, no root daemon, no
`sudo`.

### Which Macs and macOS versions work?

Apple silicon (M1 or newer) and macOS 15 (Sequoia) or newer. macOS 15 added the
in-kernel GICv3 API flintvm uses for interrupts. Intel Macs and Linux hosts are
not supported: the VMM is Hypervisor.framework-specific.

### Why not use Virtualization.framework?

Its save/restore state is encrypted with Secure Enclave-managed key material and
needs an unlocked session. flintvm's snapshots must work on a headless CI Mac and
with the screen locked, so we write our own VMM state.
[Details](snapshots-and-forks.md).

### How fast is it, really?

From the gated 2026-12-14 run on an M1 Pro (512 MiB guests, load 1.7–5.5):
cold boot p50 122 ms (1 vCPU) / 151 ms (2 vCPU) to guest init, restore →
guest reply 18.9 ms p50 (n=50), fork fan-out 8/16/32 clones in 37/72/115 ms
at the VMM (`flintvm fork -n 8` ~110–130 ms via the CLI), snapshots 37–100 ms,
`flintvm run alpine -- echo hi` p50 ~200 ms end to end with a warm image, exec
0.66 ms p50, ping 0.24 ms p50, 64 idle 512 MiB clones in 395.5 MiB, 556–714
MiB/s network, and 0 failures across ~1,800 VM lifecycles. With snapshot files
evicted from the page cache, cold restore is 25–34 ms p50 (was 49–53 ms before
prefetch; measured with idle foreign VMMs present; not gate-quality; see
[docs/benchmarks.md](benchmarks.md)); about 1 restore in 500 shows a ~1 s reply,
and the older 0.2–1.2 s soak-warmup caveat has not been re-measured with
prefetch. [README](../README.md) has the full table and
[docs/benchmarks.md](benchmarks.md) the distributions.

### Does it work with the screen locked?

Yes. Snapshots and restores do not depend on GUI session state or the Secure
Enclave. That is the point of owning the VMM.

### Can I run x86-64 images?

No. Guests are ARM64. `linux/arm64/v8` OCI images work; x86-64 images are
rejected (there is no emulation).

### Can I run arbitrary OCI images?

Yes, for `linux/arm64/v8`: flintvm resolves the manifest, flattens layers and
builds an ext4 root disk, preserving ownership, xattrs and the image config.
`flintvm run` auto-pulls a missing image with progress (or use `flintvm pull`).
Images that need a container runtime's namespaces or multiple system services
may need an init of their own.

### How much memory and how many CPUs can a VM have?

Defaults are 2 vCPUs and 512 MiB. `--cpus` is clamped to the host's cores (max
8), `--mem` accepts `512m`, `1g`, `2048`, up to 64 GiB. The daemon enforces a
total budget of 60% of host RAM by default (`FLINTVM_VM_BUDGET_MIB` or
`flintvm daemon config set vm_budget`). Forks share clean pages, so many clones
are much cheaper than their nominal memory.

### Is it secure enough for untrusted code?

Not yet. The guest is not a security boundary against the host in 0.1, and the
VMM has not been hardened or fuzzed to Firecracker's level. Run trusted
workloads. The daemon API is a 0600 unix socket owned by your user. Snapshot
files are plaintext and contain guest memory. See [SECURITY.md](../SECURITY.md).

### Does networking work without root?

Yes. The VMM includes a userspace IPv4 NAT (slirp-style): outbound
TCP/UDP/DNS/ICMP and host→guest port forwarding (`-p 8080:80`), no sudo and no
helper, on by default (`--net user`). Measured throughput is ~714 MiB/s.
`socket_vmnet` mode exists for a real LAN address but needs its privileged
daemon. IPv6 is not implemented in the userspace stack.

### Does `flintvm run` pull images automatically?

Yes. A missing image is pulled with progress on stderr; `-q` silences it. The
pull is cached in `~/.flintvm/images`, so later runs need no network.

### Can I share folders with the host?

`flintvm cp SRC DST` copies files and directories between host and guest
(`NAME:/path`; directories use tar over exec). For a live project directory, use
`--mount HOST:/work`; see [virtio-fs.md](virtio-fs.md).

### Can I run Docker inside flintvm?

Yes. `docker:27-dind` boots and a plain `dockerd` starts inside the guest; the
pinned kernel has cgroup v2, overlayfs and nftables NAT. flintvm does not manage
containers for you — start `dockerd` and use the Docker CLI as usual:
`flintvm run -d --name docker -m 1g docker:27-dind`, then
`flintvm exec docker -- sh -c 'dockerd >/tmp/dockerd.log 2>&1 &'`.

### Can I use it with Kubernetes or Docker Compose?

Not yet. flintvm exposes a local HTTP API and a Rust client; a Kubernetes CRI or
Compose provider is future work. Each VM is a long-lived machine, not a pod
sandbox.

### Are snapshots portable between Macs?

No. They encode CPU and device state for a specific VMM build and host. Moving
them to another macOS build or chip is unsupported (and untested). Treat them as
local checkpoints. Exporting a disk image is a separate, future feature.

### Does `flintvm fork` work today?

Yes. `flintvm fork SNAPSHOT -n 4` restores clones in parallel, each with its own
disk clone, MAC and clock/RNG reseed; 8 clones take ~110–130 ms via the CLI.
Snapshots, forks and warm stop are limited to VMs with at most 4 vCPUs; a 5+
vCPU VM is refused with a hint. Clones inherit the image's machine-id and SSH host keys;
rotate them if that matters to you.

### Where do images, VMs and snapshots live?

Under `~/.flintvm` (`FLINTVM_DATA_DIR` overrides): `images/`, `vms/<id>/`,
`state.db`, `logs/`. Uninstalling the binaries leaves that state in place; `rm
-rf ~/.flintvm` removes everything.

### How do I upgrade?

Re-run the installer. It replaces `bin/` and `share/flintvm/` and keeps state. Pin
a version with `--version`.

### Why "flintvm"?

Flint makes the spark: the VMM is built on ignition and modelled on Firecracker.
The `vm` keeps it apart from the many other projects called flint.

### How can I contribute?

See [CONTRIBUTING.md](../CONTRIBUTING.md). We use the DCO: `git commit -s`.
