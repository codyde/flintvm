# Getting started

flint runs ARM64 Linux microVMs on Apple silicon Macs. This page takes you from
a clean Mac to a booted VM, a snapshot and a fork.

## Requirements

| | |
|---|---|
| Mac | Apple silicon (M1 or newer). Intel Macs are not supported. |
| macOS | 15 (Sequoia) or newer. The VMM uses the in-kernel GICv3 API. |
| Disk | ~2 GB for the binaries, kernel and first image; snapshots use more. |
| Network | Only to download releases and pull OCI images. |
| sudo | Never. flint installs into your home directory and uses no helper daemons. |

You do **not** need Xcode, Homebrew, Docker, or a Linux VM to run flint. You do
need Xcode Command Line Tools if you build from source.

## Install

```sh
curl -fsSL https://raw.githubusercontent.com/codyde/flint/main/install.sh | sh
```

The installer:

1. checks macOS 15+ and arm64 (with a clear message if you are in a Rosetta
   shell),
2. downloads `flint-<version>-darwin-arm64.tar.gz` from GitHub Releases,
3. verifies its sha256,
4. installs `flint`, `flintd` and `flint-vmm` into `~/.flint/bin`, and the guest
   kernel and agent into `~/.flint/share/flint`,
5. re-applies the ad-hoc hypervisor signature to `flint-vmm` if macOS or a
   download stripped it,
6. prints the `PATH` line to add.

Install somewhere else (for example a Homebrew prefix) with:

```sh
curl -fsSL .../install.sh | sh -s -- --prefix /opt/homebrew
```

or pin a version:

```sh
curl -fsSL .../install.sh | sh -s -- --version 0.1.0
```

A Homebrew tap (`codyde/flint/flint`) is prepared in
`packaging/homebrew/flint.rb`; the installer is the supported path for v0.1.

## Check the Mac

```console
$ flint doctor
flint doctor
✓ macOS                   27.2.1 (needs 15+)
✓ Apple silicon           Apple M1 Pro
✓ flint-vmm               ~/.flint/bin/flint-vmm
✓ hypervisor entitlement  com.apple.security.hypervisor present
✓ kernel                  ~/.flint/assets/vmlinux · 16.3 MiB
✓ flint-agent             ~/.flint/assets/flint-agent · 751.0 KiB
✓ images                  1 image · 2.00 GiB · ~/.flint/images
✓ e2fsprogs               mke2fs · /opt/homebrew/opt/e2fsprogs/sbin/mke2fs
✓ disk space              17 GiB free
✓ flintd                  0.1.0 (process) on ~/.flint/flintd.sock

all 10 checks passed
```

`flint doctor` exits non-zero if a hard requirement is missing, and every
failure includes a `fix:` line. Optional checks (no images yet, a stopped
daemon) print `!` and still exit 0. `flint doctor --json` is machine-readable.

## Pull an image, boot your first VM

Images are pulled explicitly, like `docker pull`:

```console
$ flint pull alpine
resolve: resolving alpine
download: 1 of 1 layers need download
verify: verified 9da433b04da5
flatten: layer 1/1
extract: 522 entries, 9.0 MiB content, 2.0 GiB disk
metadata: restored ownership/xattrs for 522 entries
done: image ready in 1583 ms
✓ docker.io/library/alpine:latest  pulled · 2.00 GiB · 1.71 s
```

Then boot it:

```sh
flint run alpine -- uname -a
```

You should see a banner with the boot time, the command's output, and the VM
removed when it exits:

```console
$ flint run alpine -- uname -a
✓ hello  docker.io/library/alpine:latest · 2 vCPU · 512 MiB · net user  booted in 480 ms
Linux hello 6.1.155+ #1 SMP Thu Dec 18 15:12:13 UTC 2025 aarch64 Linux
hello removed · total 733 ms
```

Without `--`, `flint run` opens an interactive shell in a fresh VM:

```sh
flint run
```

The VM is removed when you exit the shell. Add `--keep` to keep it, or
`flint run -d` to boot in the background and print its name.

## Everyday commands

```sh
flint ls                          # NAME STATE IMAGE CPUS MEM AGE ID
flint exec web -- ps aux          # stream stdout/stderr, propagate the exit code
flint shell web                   # interactive PTY; Ctrl-] detaches
flint cp ./index.html web:/srv/   # NAME:/path on either side
flint logs web --tail 50          # guest console
flint inspect web                 # details, including the fork parent
flint stop web
flint rm web
flint rm -f web                   # stop and remove in one step
```

Names are friendly (`amber-fern`, `base`), and commands accept a unique prefix
of a name or id. Every read command takes `--json`.

## Snapshot and fork

```sh
flint run -d --name base -m 256m alpine
flint snapshot base --name clean
flint fork clean -n 4
flint ls
```

A snapshot saves CPU state, GIC state, guest RAM and a disk clone. A fork boots
copies that share clean memory pages copy-on-write and get their own disk
clones. On an M1 Pro, a 256 MiB VM snapshots in ~100 ms and each fork boots in
~40–120 ms; see [snapshots-and-forks.md](snapshots-and-forks.md).

Forked VMs keep the snapshot's hostname. The agent reseeds the clock and RNG on
restore; if the guest listener cannot be reached the VMM logs a warning and the
clone continues.

`flint fork SOURCE --no-start` creates the clones without booting them.

## Images

Images are OCI registry images for `linux/arm64`, pulled at runtime and
converted to an ext4 root disk by `crates/flint-image`:

```sh
flint pull alpine            # or python:3.12-slim, ubuntu:24.04, ghcr.io/you/app
flint images                 # reference, id, logical size, rootfs path, age
flint run alpine -- cat /etc/alpine-release
```

The store lives in `~/.flint/images`; layer blobs are resumable and verified by
digest, and later boots reuse the cached image with an APFS clone. `flint run`
requires the image to be pulled first (there is no auto-pull yet) and will tell
you so. Images must be `linux/arm64/v8`; x86-64 images are rejected.

The image's entrypoint, command, environment and working directory are
preserved from the OCI config, so running an image with no command uses its
default.

## Networking

The VMM includes a userspace NAT (slirp-style) next to virtio-net: outbound
TCP/UDP/DNS/ICMP and host→guest port forwarding work without sudo, and a
built-in DHCP server covers images that ignore the kernel command line.

```sh
flint run -d --name web -p 8080:80 nginx
curl http://127.0.0.1:8080/
```

`flint run --net none` boots without a NIC. For a real LAN address,
`socket_vmnet` mode is available to users who install its privileged daemon.
Networking is on by default (`--net user`).

## The daemon

`flint` auto-starts `flintd` on first use. The daemon owns VM state
(`~/.flint/state.db`), the image store and the event stream.

```sh
flint daemon status
flint daemon start | stop | restart
flint daemon install      # launchd agent, starts flintd at login
flint daemon uninstall
flint daemon config ls
flint daemon config set vm_budget 6144   # MiB
flint info
flint events                              # state changes as they happen
```

The API is HTTP/JSON on `~/.flint/flintd.sock` (mode 0600); see
[docs/CLI.md](CLI.md) for the endpoints.

## Files

```
~/.flint/
  bin/                 flint, flintd, flint-vmm (installer)
  share/flint/         vmlinux, flint-agent (installer)
  assets/              links the daemon reads (kernel, agent)
  flintd.sock          API socket (0600)
  state.db             SQLite: VMs, snapshots, images
  config.json          optional daemon settings
  logs/flintd.log      daemon log
  images/              OCI layer cache and built root disks
  vms/<id>/            disk.img, console.log, control.sock, vsock.sock, snapshots/
```

`FLINT_DATA_DIR` moves the whole tree.

## Upgrading and uninstalling

Re-run the installer to upgrade; it replaces the binaries and assets and leaves
`~/.flint` state (VMs, snapshots, images) alone.

```sh
rm -f ~/.flint/bin/{flint,flintd,flint-vmm}
rm -rf ~/.flint/share/flint ~/.flint/share/doc/flint
rm -f ~/.flint/assets/{vmlinux,flint-agent}
# optional: remove all daemon state and images
rm -rf ~/.flint
```

## Troubleshooting

| Symptom | Fix |
|---|---|
| `flint install: flint runs Linux microVMs on macOS` | You are not on macOS. |
| `this shell is running under Rosetta` | Open a native arm64 terminal (`arch -arm64 /bin/zsh`) and reinstall. |
| `macOS … is too old` | Update to macOS 15+. The in-kernel GIC API is required. |
| `flint-vmm was not found` | Set `FLINT_VMM=/path/to/flint-vmm`, or put it next to `flintd`. |
| `hypervisor entitlement … missing` | `codesign -s - -f --entitlements flint.entitlements ~/.flint/bin/flint-vmm` (the repo's entitlements file). |
| `kernel asset: no kernel at ~/.flint/assets/vmlinux` | Set `FLINT_KERNEL` or copy an uncompressed arm64 Linux `Image` there. |
| `image "alpine" is not pulled yet` | Run `flint pull alpine` (images are not auto-pulled). |
| `flint-vmm exited before the guest was ready` | Run `flint logs NAME`; the hint shows the console tail. Usually the kernel has no virtio-blk or the init path is wrong (`FLINT_INIT`). |
| `no VM matching "x"` | `flint ls` shows names; `flint run` creates one. |
| First command is slow | `flintd` starts on demand; subsequent commands are fast. |
| VM tests fail in CI | GitHub's hosted macOS runners cannot use HVF. Use a self-hosted Mac. |

Logs: `~/.flint/logs/flintd.log`, and per-VM `console.log`.
