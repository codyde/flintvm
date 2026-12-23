# flint-agent

The flintvm guest agent: a static aarch64-musl binary that runs as PID 1
(`init=/sbin/flint-agent`) in every flintvm microVM and serves the host on vsock
port **5252**. Its contract is [docs/PROTOCOL.md](../../docs/PROTOCOL.md) §1;
the wire types are shared with host tooling through
[`crates/flint-proto`](../flint-proto).

## What it does

**PID 1 duties**

- mounts `devtmpfs` on `/dev`, `proc`, `sysfs`, `devpts` on `/dev/pts`,
  `tmpfs` on `/run`, `/tmp` and `/dev/shm`, **cgroup v2 on `/sys/fs/cgroup`**
  and `mqueue` on `/dev/mqueue` (when the kernel has them), so `dockerd` and
  `containerd` run unmodified; creates `/dev/ptmx`, `/dev/fd`,
  `/dev/std{in,out,err}` when the image lacks them;
- sets the hostname from `flint.hostname=` on the kernel cmdline;
- brings up `lo`, and configures `eth0` from
  `flint.ip=<cidr> flint.gw=<ip> flint.dns=<ip>[,<ip>]` using ioctls plus a
  netlink default route (no `ip` binary, no DHCP client needed), writing
  `/etc/resolv.conf`;
- reaps every child (orphans included) on a dedicated thread; exec waiters get
  their status through a pid-keyed channel so nothing is lost or double-reaped;
- on SIGTERM/SIGINT or the `shutdown` op: `sync()` then
  `reboot(LINUX_REBOOT_CMD_POWER_OFF)` (or `..._RESTART` for `reboot: true`);
- prints `FLINT_AGENT_READY v=0.3.10 uptime_ms=N` to `/dev/console` (falling
  back to `/dev/kmsg`) once the vsock listener is bound.

**Protocol ops:** `ping`, `exec` (pipe and PTY modes; stdin/stdin_close/resize/
signal frames; exit code or signal; true stdout/stderr separation in pipe
mode), `read_file`, `write_file` (chunked, exact modes, optional mkdirs),
`sync` (clock_settime + `RNDADDENTROPY` with full entropy credit), `configure`,
`shutdown`, `tcp_connect` (turn the vsock connection into a raw pipe to
`127.0.0.1:<port>` in the guest), and `image_exec` (run the image's OCI
entrypoint + cmd, or the request's args in place of cmd; same event stream as
`exec`).

Exec liveness: stdin is written by a dedicated poll-based thread, so a child
that never reads its input cannot stall the frame loop; after the main child
exits the agent drains output for 100 ms (or EOF), stops the pumps, then sends
`exit`, so a grandchild holding stdout cannot hold the operation open; a client
disconnect kills the child's process group.

**Image defaults.** The image builder may write three files, and `exec` uses
them when the request omits the corresponding field:

| file | contents |
|---|---|
| `/etc/flint/env` | one `KEY=VALUE` per line (no quoting or expansion; blank lines and `#` comments ignored; later duplicates win). Merged **under** the request's `env`: the request wins. |
| `/etc/flint/workdir` | default `cwd` (one path, trimmed) |
| `/etc/flint/user` | default `user` (OCI form: name, uid, or `user:group` / `uid:gid`, trimmed) |
| `/etc/flint/cmd.json` | the OCI entrypoint/cmd: `{"entrypoint":[...],"cmd":[...]}`, unset fields `[]`; used by `image_exec` |

`image_exec` builds its argv as entrypoint + request `args` when args are
given, else entrypoint + the image's `cmd` (Docker semantics). Both empty and
no args is an error; both empty with args runs just the args.

Fallbacks when the files are absent: `PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin`,
`HOME` from `/etc/passwd` for the resolved user (root's home if no user),
`TERM=xterm-256color` for tty requests. Request fields always override image
defaults.

**Readiness events (new, additive):** on boot and after every successful
`sync`, the agent dials the host on vsock port **5253** (CID 2) and sends one
`{"kind":"ready","version":"0.3.10","uptime_ms":N,"boot_id":"..."}` frame, then
closes. Retries five times with 100–800 ms backoff; never blocks init. The host
listens on the VMM's `<vsock-uds>_5253` unix socket. `sync` remains the
authoritative restore signal; the ready event is a push notification for
`flintvmd`.

Exec is implemented with `fork`/`execve` (no tokio, no shell wrapper). The
child gets its argv/envp resolved before the fork, so nothing allocates between
fork and exec. A PTY exec calls `setsid` + `TIOCSCTTY`; `resize` maps to
`TIOCSWINSZ`; `signal` targets the child's process group.

## Build

This crate is its own Cargo workspace because it cross-compiles for
`aarch64-unknown-linux-musl` while the main workspace builds for the macOS host.
It depends on `../flint-proto` by path, so that crate must stay
OS-independent (it is).

```sh
crates/flint-agent/scripts/build-agent.sh
# dist/flint-agent-aarch64              static aarch64-musl binary
# dist/flint-agent-aarch64.sha256       sha256 of the binary
```

The script works on macOS and on Linux (with `rustup target add
aarch64-unknown-linux-musl`), remaps absolute build paths with
`-C remap-path-prefix` for reproducible bytes, writes `dist/flint-agent-aarch64`
and its `.sha256`, and accepts extra cargo args (`-j 4`). `.cargo/config.toml`
pins `rust-lld` and `link-self-contained=yes`, same as the spike init.

Inside a VM: `flint-agent --version` prints `flint-agent 0.3.10`.

Tests (framing, request parsing, cmdline parsing, netlink layout, and loopback
tests that run the real serve loop and host client over a socketpair, including
fork/exec, PTY, signal and file round-trips):

```sh
cd crates/flint-agent && cargo test
```

The agent crate only builds for Linux (`AF_VSOCK`, ioctls), so run these on a
Linux host, not on macOS. `flint-proto`, `flint-agent-client` and
`flint-devices` tests run on either.

## Test client

`crates/flint-agent-client` (main workspace) is a library plus
`flint-agent-client` CLI that speaks the Firecracker hybrid-vsock UDS protocol:
connect, `CONNECT 5252\n`, expect `OK <port>\n`, then frames. The library
(`AgentClient`) is what the flintvm CLI should reuse for `flintvm exec`,
`flintvm shell` and `flintvm cp`.

```sh
cargo build --release -p flint-agent-client
CLI=target/release/flint-agent-client

$CLI --uds /path/v.sock --timeout 10 ping
$CLI --uds /path/v.sock forward --local 8080 --guest 80   # flintvm run -p 8080:80
$CLI --uds /path/v.sock ready-listen --expect 2           # readiness on <uds>_5253
$CLI --uds /path/v.sock exec -- uname -a
$CLI --uds /path/v.sock exec --tty --rows 30 --cols 100 -- sh
$CLI --uds /path/v.sock exec --stdin input.txt -- cat
$CLI --uds /path/v.sock put ./big.bin /tmp/big.bin
$CLI --uds /path/v.sock get /tmp/big.bin ./copy.bin
$CLI --uds /path/v.sock sync
$CLI --uds /path/v.sock bench --runs 50 --cmd true
```

`exec` streams the child's stdout/stderr to the local streams and exits with
the child's code (128+signal for a signal death), so it composes with shell
redirects. `forward` listens on 127.0.0.1 and opens a fresh vsock connection
per accepted TCP connection, so `flintvm run -p 8080:80` works without guest
networking. The `AgentClient` library and `Forwarder`/`listen_ready` helpers are
intended for `flintvmd`.

## End-to-end test on Apple silicon

`scripts/e2e.sh` builds the agent and the client, builds a 256 MiB Alpine rootfs
with the agent at `/sbin/flint-agent`, boots it with `flintvm-vmm` and exercises
every op, including a 5 MiB file round trip with a sha256 match and a 50-run
exec latency bench.

```sh
tools/m1-sync agent
tools/m1 'cd ~/flint/work/agent && crates/flint-agent/scripts/e2e.sh'
```

Environment overrides: `FLINTVM_ASSETS` (default `~/flint/assets`),
`FLINTVM_VMM` (default `~/flint/work/main/target/release/flintvm-vmm`; built and
signed from this worktree if missing), `WORK` (default
`~/flint/work/agent-e2e`, kept outside the synced worktree because
`tools/m1-sync` clears it), `E2E_STOP=sigterm` to stop the guest with
`kill -TERM 1` instead of the `shutdown` op (tests the signal handler),
`E2E_TIMEOUT` (default 30) to bound each client operation.

Until the vsock fixes in this branch (see the e2e output) are merged into the
main VMM, point `FLINTVM_VMM` at this lane's build:

```sh
cargo build --release -p flint-vmm-bin
codesign -s - -f --entitlements flint.entitlements target/release/flintvm-vmm
FLINTVM_VMM=$PWD/target/release/flintvm-vmm crates/flint-agent/scripts/e2e.sh
```

The script never needs root: VMM vsock UDS + HVF with the hypervisor
entitlement, and the guest agent runs as root *inside* the VM.

## Status

`ping`, `exec` (pipe + PTY, stdin/resize/signal), `read_file`, `write_file`,
`sync`, `configure` (hostname and static eth0), `shutdown` and `tcp_connect`
are implemented and exercised end to end by `scripts/e2e.sh` on an M1,
including SIGTERM and two forwarded HTTP requests. Readiness events are
verified on boot and after `sync`.

Known issue (VMM side, not the agent): one run out of ~7 stalled in the middle
of a 5 MiB `read_file` upload. The guest agent thread was blocked writing to
its vsock socket (waiting for credit), the VMM's vsock reactor was idle in
`poll`, and the guest vCPU was spinning on vsock MMIO; a new connection could
still `ping` but a later `exec` hung. The prime suspect is
`Virtqueue::pop_avail` dropping a descriptor chain it cannot parse without
returning it as used (or missing acquire fences on the avail ring), which
permanently stalls the guest's TX queue. The VMM lane should own that
investigation; `flint-agent-client --timeout` and the e2e's `E2E_TIMEOUT` keep
such a stall from hanging test runs.

