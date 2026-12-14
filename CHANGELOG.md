# Changelog

All notable changes to flint are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and flint uses
[Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [1.0.1] - 2026-12-14

**Data-loss fix: virtio-blk rejected descriptors > 1 MiB; large writes were
lost. Everyone on 1.0.0 should upgrade.**

### Added

- **Per-VM egress policy.** `--net full|none|dev|llm|allow:<domains,cidrs,port:N>`
  (also a JSON object or `@file`) filters guest egress in the userspace gateway:
  DNS queries are checked by QNAME (denied names get an in-band `REFUSED`, allowed
  answers' A records become allowed IPs for their TTL), denied TCP gets RST and
  denied UDP gets ICMP administratively-prohibited, and host LAN / link-local /
  cloud-metadata ranges are blocked even in `full` (use `--allow-lan` or an
  explicit CIDR). Includes `dev`/`llm` presets, live updates and a bounded audit
  log: `flint net policy NAME [SPEC]`, `flint net log NAME`, `net.denied` events,
  `GET/POST /v1/vms/{key}/net`, `GET /v1/vms/{key}/net/log`.

### Fixed

- **virtio-blk data loss.** The device rejected any request descriptor larger
  than 1 MiB with `VIRTIO_BLK_S_IOERR`, but Linux virtio-blk submits 4 MiB
  descriptors for large reads/writes. ext4 logged `failed to convert unwritten
  extents ... potential data loss` and large files (packages, `python3`,
  imported images) became holes/zeros after `flint stop` + import/reboot. Fixed
  by copying descriptor data in bounded 1 MiB chunks (reads, writes and
  GET_ID) instead of rejecting or pre-allocating the whole descriptor.
- **Guest sync now reaches the host.** `VIRTIO_BLK_F_FLUSH` is advertised, so
  guest `sync`/fsync sends `VIRTIO_BLK_T_FLUSH` and the VMM `fsync`s the disk
  (previously the handler existed but the feature was never offered). Includes
  lane/blkflush (8dc3c7d) with attribution. The device also `sync_all`s on
  drop.
- **`flint stop` is graceful.** It asks the guest agent to sync and power off
  first (falling back to the control stop/signals for dead or agent-less VMs),
  so the guest page cache is flushed before the VMM exits. A regression step
  in `tests/e2e-mac.sh` writes 4×16 MiB files, stops the VM, imports the disk,
  boots it and verifies `sha256sum -c`.

## [1.0.0] - 2026-12-14

First stable release. Apple silicon and macOS 15+ only, built for trusted
workloads. See the limitations at the end.

### Added

- **CLI (`flint`)**: `run`, `exec`, `shell`, `cp` (files and directories),
  `ls`/`ps`, `inspect`, `logs` (guest and VMM), `connect` (raw guest vsock),
  `stop`/`start`/`rm`, `snapshot`, `snapshots ls|inspect|rm|prune`, `fork`,
  `pull`, `images [import|rm]`, `events`, `info`, `doctor`, `daemon
  status|start|stop|restart|install|uninstall|config`, `completions`.
  Human output by default; `--json` on read commands; names/ids/prefixes
  accepted; label filters (`--filter label=k=v`).
- **Daemon (`flintd`)**: HTTP/1.1 + JSON API v1 on `~/.flint/flintd.sock`
  (0600), SQLite state, lifecycle, image store, snapshot/fork management, SSE
  events, launchd install, auto-start from the CLI, orphan sweep and adoption
  after a daemon restart.
- **VMM (`flint-vmm`)**: Hypervisor.framework ARM64 microVMs with in-kernel
  GICv3, virtio-mmio block/net/vsock/rng/balloon, console, VMM control socket,
  `--help`/`--version`, and a seatbelt sandbox profile.
- **Snapshots and forks**: full CPU/GIC/RAM/disk snapshots, `MAP_PRIVATE`
  copy-on-write restores, parallel forks with per-clone MAC and clock/RNG
  reseed, snapshot labels, fork labels and name prefixes, prune.
- **Images**: OCI `linux/arm64` pull with resumable digest-verified layers,
  whiteout-aware flattening, ext4 build without sudo, APFS clone per VM,
  `images import` for prebuilt ext4 disks, and image config/entrypoint
  preservation.
- **Guest networking**: userspace IPv4 NAT (slirp-style) with DHCP, DNS, ICMP
  and host→guest forwards; no sudo, no helper daemon. `socket_vmnet` mode for a
  real LAN address.
- **Guest agent**: static aarch64-musl PID 1 that mounts the filesystem,
  configures networking, serves exec (pipe/PTY), files, `sync`, `configure`,
  `shutdown`, readiness pushes, and reseeds clock/RNG after restore.
- **Guest kernel**: pinned Linux 6.18.67 flint build (no modules) with virtio,
  cgroup v2 and nftables NAT, so plain `dockerd` starts in a guest. Reproducible
  build script, config, and a GPL corresponding-source bundle.
- **Packaging**: `scripts/release.sh` (signed tarball + sha256, agent built by
  `scripts/build-agent.sh`), `install.sh` (curl-to-shell, no sudo, sha256
  enforced, native `<prefix>/share/flint` assets), Homebrew formula for a future
  tap, Linux/macOS CI, and a tag release workflow that builds the kernel on
  Linux and the tarball on macOS.
- **Docs**: README, getting started, architecture, snapshots/forks, FAQ, CLI and
  API reference, networking guide, security policy, contributing (DCO), code of
  conduct, benchmark methodology, a 60-second demo script, and a first-run DX
  review.

### Changed (since RC1)

- **Fork is parallel and fast.** Fork reserves names before insert, copies
  snapshot data in parallel, staggers clone starts, starts readiness timing
  after the running event, and retries restore/ready tightly: `flint fork -n 8`
  lands in ~110–130 ms via the CLI, and a failed clone makes the fork
  all-or-nothing (no half-created VMs). Restore sync + hostname is one agent
  operation.
- **Faster warm starts.** Background cleanup and phase timings (`--timings`)
  trim `flint run alpine -- echo hi` to ~200 ms p50; the first-run pull is
  still cached after the first boot.
- **`cp` streams directories raw.** Directory copies stream a tar over the
  guest exec channel (no 2 MB JSON-frame limit), so trees of any size work.
- **Restore latency fixed.** Virtio devices now re-assert their IRQ lines
  after the GIC state is restored, taking restore → first agent reply from
  225 ms to **18.9 ms p50** (n=50; p90 19.9 ms). The benchmark harness and the
  official 2026-12-14 run (`docs/benchmarks.md`, `bench/results/`) are in tree:
  cold boot 122 ms (1 vCPU) / 151 ms (2 vCPU) p50, fork fan-out 8/16/32 in
  37/72/115 ms, 64/64 idle clones in 395.5 MiB, 556–714 MiB/s network, and
  0 failures across ~1,800 VM lifecycles.
- **Robustness.** Failed VM creates remove their half-created directories; a
  race in concurrent name reservation is fixed; fork refuses mismatched
  vCPU/memory overrides and snapshots refuse VMs with more than 2 actual vCPUs
  (1.0 restore limit, even though the 4-vCPU restore soak passes).
- **Tests/CI.** macOS-hosted and self-hosted HVF test gating; the flint-image
  config test matches `/etc/flint/version`; CI is green; `tests/e2e-mac.sh`
  covers restore hostname and 12 end-to-end steps; the Hypervisor.framework
  job runs only when a runner is configured.
- Guest assets are found natively at `<exe>/../share/flint` (or `$FLINT_ASSETS`),
  then `~/.flint/assets`; release installs need no symlinks.
- `flint run IMAGE` with no command runs the image's entrypoint/command, or a
  shell when the image has none.
- Version is 1.0.0 across `flint`, `flintd`, `flint-vmm`, the guest agent and
  the Homebrew formula.

### Fixed

- Idle guests burning a host core: the virtio-vsock event queue completed every
  posted buffer with `len = 0`, causing a kernel-speed refill loop. Fixed; idle
  VM CPU is ~0.007%.
- Vsock transport is reset on restore so forks get a clean connection state.
- Exec uses a threadless wait path; exec round trip is sub-millisecond on the
  testbed.
- Client no longer leaves unconsumed bodies on bodyless endpoints (macOS DELETE
  reset race).
- Per-VM unix sockets live on short paths (`/tmp/flint-<uid>/`) to stay under
  the 104-byte AF_UNIX limit for long data directories.
- Image-store disk clones are writable per VM (the base stays read-only).

### Security

- No security boundary between guest and host is claimed in 1.0. Run trusted
  workloads only. See [SECURITY.md](SECURITY.md).

### Known limitations

- Apple silicon and macOS 15+ only; ARM64 Linux guests only (no x86 emulation).
- The CLI refuses to snapshot or fork VMs with more than 2 vCPUs in 1.0 (the
  4-vCPU restore soak passes 200 sequential + 4×16 concurrent restores, but
  the CLI guard stays for this release).
- Userspace networking is IPv4-only; port forwards are host-loopback only.
- Restore outliers: the first restore after the snapshot memory file leaves
  the page cache takes 0.2–1.2 s, and about one restore in 500 shows a ~1 s
  first reply (under investigation; medians are unaffected).
- The daemon API is a unix socket; no TCP listener or bearer token yet.
- Diff snapshots are implemented in the snapshot layer but not exposed by the
  CLI; snapshots are full memory + disk images.
- `cp` to a directory in the guest needs `tar` in the guest (busybox is enough).
- Docker works with a plain `dockerd` inside the guest, but flint is not a
  container runtime and does not manage images/containers for you.

[1.0.1]: https://github.com/codyde/flint/releases/tag/v1.0.1
[1.0.0]: https://github.com/codyde/flint/releases/tag/v1.0.0
