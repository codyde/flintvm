# Getting started

flintvm runs ARM64 Linux microVMs on Apple silicon Macs. This page takes you from
a clean Mac to a booted VM, a snapshot, a fork, and Docker inside a guest.

## Requirements

| | |
|---|---|
| Mac | Apple silicon (M1 or newer). Intel Macs are not supported. |
| macOS | 15 (Sequoia) or newer. The VMM uses the in-kernel GICv3 API. |
| Disk | ~2 GB for the binaries, kernel and first image; snapshots use more. |
| Network | Download releases, pull OCI images and build the optional agent image. |
| sudo | Never. flintvm installs into your home directory and uses no helper daemons. |

You do **not** need Xcode, Homebrew, Docker, or a Linux VM to run flintvm. You do
need Git for host repo operations (the macOS Git stub may prompt to install
Command Line Tools), and Command Line Tools if you build from source.

## Install

```sh
curl -fsSL https://flintvm.buildwithcode.io/install.sh | sh
```

The installer:

1. checks macOS 15+ and arm64 (with a clear message if you are in a Rosetta
   shell),
2. downloads `flintvm-<version>-darwin-arm64.tar.gz` from the distribution host,
3. verifies its sha256,
4. installs `flintvm`, `flintvmd` and `flintvm-vmm` into `~/.flintvm/bin`, and the guest
   kernel, agent and standalone ext4 tools into `~/.flintvm/share/flintvm`,
5. re-applies the ad-hoc hypervisor signature to `flintvm-vmm` if macOS or a
   download stripped it,
6. announces and adds the PATH entry for new terminals (zsh, login bash or
   fish, default prefix). Paste the final command in your current terminal;
   an installer running in a pipe cannot change its parent's environment.
   Use `sh -s -- --no-modify-path` or `FLINTVM_NO_MODIFY_PATH=1 sh` on the
   right side of the pipe to skip shell edits.

Install somewhere else (for example a Homebrew prefix) with:

```sh
curl -fsSL https://flintvm.buildwithcode.io/install.sh | sh -s -- --prefix /opt/homebrew
```

or pin a version:

```sh
curl -fsSL https://flintvm.buildwithcode.io/install.sh | sh -s -- --version 0.4.0
```

A Homebrew tap (`codyde/flint/flintvm`) is prepared in
`packaging/homebrew/flintvm.rb`; the installer is the supported path for 1.0.

## Check the Mac

With the default prefix:

```console
$ flintvm doctor
flintvm doctor
✓ macOS                   27.2.1 (needs 15+)
✓ Apple silicon           Apple M1 Pro
✓ flintvm-vmm               ~/.flintvm/bin/flintvm-vmm
✓ hypervisor entitlement  com.apple.security.hypervisor present
✓ kernel                  ~/.flintvm/share/flintvm/vmlinux · 17.4 MiB
✓ flint-agent             ~/.flintvm/share/flintvm/flint-agent · 787.9 KiB
· images                  empty cache · first run downloads the image
✓ e2fsprogs               mke2fs · ~/.flintvm/share/flintvm/mke2fs
✓ disk space              17 GiB free
· flintvmd                  idle · starts automatically when needed

all 10 checks passed
Next: flintvm run alpine -- uname -a
```

`flintvm doctor` exits non-zero if a hard requirement is missing, and every
failure includes a `fix:` line. An empty cache and idle daemon are normal.
`!` indicates an optional warning. `flintvm doctor --json` is machine-readable.

Assets are found at `<exe>/../share/flintvm` (the release layout), then
`$FLINTVM_ASSETS`, then `~/.flintvm/assets`. A tarball install needs no environment
variables or symlinks.

## Boot your first VM

`flintvm run` auto-pulls a missing image, with progress on stderr (`-q` silences
it), then boots:

```console
$ flintvm run alpine -- uname -a
First use: downloading alpine and preparing its Linux disk. Later runs use the local copy.
resolve: resolving alpine
download: 1 of 1 layers need download
verify: verified 9da433b04da5
flatten: layer 1/1
extract: 527 entries, 9.0 MiB content, 2.0 GiB disk
metadata: restored ownership/xattrs for 527 entries
done: image ready in 1567 ms
✓ brave-ibex  alpine:latest · 2 vCPU · 512 MiB · net user  booted in 158 ms
Linux brave-ibex 6.18.67-flint #1 SMP 2024-01-01 00:00:00 UTC aarch64 Linux
brave-ibex removed in the background · total 1.76 s
```

The VM is removed when the command exits. Without `--`, `flintvm run` opens an
interactive shell in a fresh VM:

```sh
flintvm run
```

Add `--keep` to keep it, or `flintvm run -d` to boot in the background and print
its name. `flintvm run IMAGE` with no command runs the image's entrypoint/command
when it defines one.

## Everyday commands

```sh
flintvm ls                          # NAME STATE IMAGE CPUS MEM PORTS AGE ID
flintvm exec web -- ps aux          # stream stdout/stderr, propagate the exit code
flintvm shell web                   # interactive PTY, resize forwarded; Ctrl-] detaches
flintvm connect web 5252            # raw guest vsock port (agent); Ctrl-] detaches
flintvm cp ./index.html web:/srv/   # NAME:/path on either side; files and directories
flintvm logs web --tail 50          # guest console
flintvm logs web --vmm              # VMM events and diagnostics
flintvm inspect web                 # details, including the fork parent
flintvm stop web
flintvm rm web
flintvm rm -f web                   # stop and remove in one step
```

Names are friendly (`amber-fern`, `base`), and commands accept a unique prefix
of a name or id. Every read command takes `--json`; `ls --filter label=team=dx`
filters by label.

## Snapshot and fork

```sh
flintvm run -d --name base alpine
flintvm snapshot base --name clean       # at most 4 vCPU VMs
flintvm fork clean -n 4
flintvm ls
```

A snapshot saves CPU state, GIC state, guest RAM and a disk clone. A fork boots
copies in parallel; they share clean memory pages copy-on-write and get their
own disk clones, MAC and clock/RNG reseed. On the M1 Pro testbed, restore →
guest reply is 18.9 ms p50, a 2 vCPU / 512 MiB VM snapshots in 37–100 ms, and
`flintvm fork -n 8` lands in ~110–130 ms.
See [snapshots-and-forks.md](snapshots-and-forks.md).

Snapshot and fork take labels:

```sh
flintvm snapshot base --name clean --label stage=clean
flintvm fork clean -n 8 --name-prefix demo- --label suite=demo
flintvm snapshots ls --label stage=clean
flintvm snapshots inspect base/clean
```

`flintvm fork SOURCE --no-start` creates the clones without booting them.
Snapshots are limited to at most 4 vCPU VMs; a 5-vCPU VM is refused with a hint.
VMs with 1–4 vCPUs snapshot, restore, fork and warm-stop, including cores parked
in WFI or PSCI CPU_OFF at capture time.

## Images

Images are OCI registry images for `linux/arm64`, converted to an ext4 root disk
by `crates/flint-image`:

```sh
flintvm pull alpine            # or python:3.12-slim, ubuntu:24.04, ghcr.io/you/app
flintvm images                 # reference, kind, id, logical size, labels, age
flintvm run alpine -- cat /etc/alpine-release
```

The store lives in `~/.flintvm/images`; layer blobs are resumable and verified by
digest, and later boots reuse a read-only base with an APFS clone. Images must
be `linux/arm64/v8`; x86-64 images are rejected. `flintvm images import NAME
disk.ext4` registers a prebuilt arm64 ext4 disk.

The image's entrypoint, command, environment and working directory are
preserved from the OCI config, so running an image with no command uses its
default.

## Networking

The VMM includes a userspace IPv4 NAT (slirp-style) next to virtio-net: outbound
TCP/UDP/DNS/ICMP and host→guest port forwarding work without sudo, and a
built-in DHCP server covers images that ignore the kernel command line.
Measured throughput is ~556–714 MiB/s.

```sh
flintvm run -d --name web -p 8080:80 nginx
curl http://127.0.0.1:8080/
```

Egress is a policy, per VM. The default (`--net full,host:none`) is everything
public but not your Mac's `localhost`: add `host:PORT` for one port, or use
`--net full` for all of them (`10.0.2.2` in the VM).
`--net none` blocks all egress while keeping host→guest forwards, and an
allowlist covers the interesting case:

```sh
flintvm run --net dev                     # package registries + git hosts
flintvm run --net allow:github.com,pypi.org
flintvm net policy web allow:github.com   # change a running VM's policy
flintvm net log web                       # what it tried to reach
```

DNS is filtered by name (denied names get `REFUSED`) and only the IPs an
allowed name resolves to are reachable. `full` blocks the host LAN,
link-local and cloud-metadata ranges by default; `--allow-lan` restores them,
and a `socket_vmnet` VM has no policy engine. Only IPv4 is implemented in the
userspace stack. Details: [NETWORKING.md](NETWORKING.md).

## Docker in a guest

The pinned 6.18 kernel has cgroup v2, overlayfs and nftables NAT, so a stock
Docker-in-Docker image works with a plain `dockerd`:

```sh
flintvm run -d --name docker -m 1g docker:27-dind
flintvm exec docker -- sh -c 'dockerd >/tmp/dockerd.log 2>&1 &'
flintvm exec docker -- docker run --rm hello-world
```

`flintvm run -d` boots without running the image entrypoint; starting `dockerd`
yourself is the one extra step. flintvm does not manage containers — it gives you
a machine where Docker works.

## Agent workspaces, the agent image, and host mounts

A workspace is a persistent microVM for agent work: a repo under `/work`,
warm stop/resume, forks, secrets, ports and git diff/pull.
Start in a Git repo with at least one commit. The first agent build takes
about 2–3 minutes on an M1 Pro and uses ~3 GB (12 GiB logical sparse disk).
`flintvm pull agent` can do this ahead of time. Later workspaces share the cache.

```sh
flintvm workspace create demo --image agent --repo .   # isolated copy of the repo
flintvm workspace fork demo --clone-name trial
flintvm workspace exec trial -- sh -c 'cd /work && echo hello > flint-example.txt'
flintvm workspace diff trial
flintvm workspace pull trial --branch attempt-1
git show attempt-1:flint-example.txt
flintvm rm -f trial                                 # forks are VMs
flintvm workspace stop demo                         # warm snapshot; `start` resumes
```

`flintvm mcp` starts a stdio server for an MCP client; it waits for requests.

Prefer live edits on the host directory? Use `--mount` (virtio-fs):

```sh
flintvm workspace create web --image agent --mount .:/work
flintvm run --mount ./cache:/cache:ro alpine -- ls /cache
```

`flintvm build -f Flintfile -t NAME` builds an image from a recipe in a throwaway
VM; OCI image schema is 3, and older images rebuild from cached layers
automatically (`flintvm pull IMAGE --refresh` forces it). Network egress can be
restricted per VM with `--net full|none|dev|llm|allow:…` and changed live with
`flintvm net policy NAME SPEC`; see [workspaces.md](workspaces.md),
[virtio-fs.md](virtio-fs.md), [CLI.md](CLI.md) and [NETWORKING.md](NETWORKING.md).

## The daemon

`flintvm` auto-starts `flintvmd` on first use. The daemon owns VM state
(`~/.flintvm/state.db`), the image store and the event stream.

```sh
flintvm daemon status
flintvm daemon start | stop | restart
flintvm daemon install      # launchd agent, starts flintvmd at login
flintvm daemon uninstall
flintvm daemon config ls
flintvm daemon config set vm_budget 6144   # MiB
flintvm info
flintvm events                              # state changes as they happen
```

The API is HTTP/JSON on `~/.flintvm/flintvmd.sock` (mode 0600); see
[docs/CLI.md](CLI.md) for the endpoints.

## Files

```
~/.flintvm/
  bin/                 flintvm, flintvmd, flintvm-vmm (installer)
  share/flintvm/         kernel, guest agent, presets, Flintfile, ext4 tools and source
  flintvmd.sock          API socket (0600)
  state.db             SQLite: VMs, snapshots, images
  config.json          optional daemon settings
  logs/flintvmd.log      daemon log
  kernels/             cached pinned kernel (auto-fetched when needed)
  images/              OCI layer cache and built root disks
  vms/<id>/            disk.img, console.log, vmm.log, snapshots/
  assets/              optional legacy/dev kernel and agent
/tmp/flint-<uid>/<id>/ short AF_UNIX socket paths
```

`FLINTVM_DATA_DIR` moves the whole tree.

## Upgrading and uninstalling

If the installer added a `# flintvm` PATH entry, remove that block from the
shell startup file it reported when uninstalling.

Re-run the installer to upgrade; it replaces the binaries and assets and leaves
`~/.flintvm` state (VMs, snapshots, images) alone.

### Upgrading from flint 0.1

flint was renamed to flintvm in 0.2.0. Re-running the installer (or running
any `flintvm` command) moves a 0.1 store from `~/.flint` to `~/.flintvm`: it
stops the old daemon, moves VMs, snapshots, workspaces, images and the
database, rewrites the stored paths, and leaves `~/.flint/MOVED_TO_FLINTVM`. If
VMs are still running under the old daemon nothing moves; run
`flint stop --all` and try again. The installer also rewrites the
`~/.flint/bin` PATH line it added before. Until 0.4.0, `flint` (with a one-line
note), `flintd`, `flint-vmm` and `FLINT_*` environment variables keep working.
`flintvm doctor` reports the leftover `~/.flint`; remove it with
`rm -rf ~/.flint` once nothing uses `~/.flint/bin`.

```sh
rm -f ~/.flintvm/bin/{flintvm,flintvmd,flintvm-vmm}
rm -rf ~/.flintvm/share/flintvm ~/.flintvm/share/doc/flintvm
# optional: remove all daemon state and images
rm -rf ~/.flintvm
```

## Troubleshooting

| Symptom | Fix |
|---|---|
| `flintvm install: flintvm runs Linux microVMs on macOS` | You are not on macOS. |
| `this shell is running under Rosetta` | Open a native arm64 terminal (`arch -arm64 /bin/zsh`) and reinstall. |
| `macOS … is too old` | Update to macOS 15+. The in-kernel GIC API is required. |
| `flintvm-vmm was not found` | Set `FLINTVM_VMM=/path/to/flintvm-vmm`, or put it next to `flintvmd`. |
| `hypervisor entitlement … missing` | `codesign -s - -f --entitlements flint.entitlements ~/.flintvm/bin/flintvm-vmm` (the repo's entitlements file). |
| `kernel: flintvm kernel not installed` | `flintvm pull alpine` fetches the pinned kernel, or set `FLINTVM_KERNEL` to an uncompressed arm64 Image. |
| `flintvm-vmm exited before the guest was ready` | Run `flintvm logs NAME --vmm`; the hint shows the console tail. Usually the kernel has no virtio-blk or the init path is wrong (`FLINTVM_INIT`). |
| `no VM matching "x"` | `flintvm ls` shows names; `flintvm run` creates one. |
| Snapshot refused | snapshots/fork/warm stop support at most 4 vCPUs; recreate with `--cpus 4` or fewer. |
| First command is slow | `flintvmd` starts on demand and the first image pull is cached; later runs are fast. |
| VM tests fail in CI | GitHub's hosted macOS runners cannot use HVF. Use a self-hosted Mac. |

Logs: `~/.flintvm/logs/flintvmd.log`, and per-VM `console.log` / `vmm.log`.
