# flint protocols (v1 contract)

Changing anything here needs the lead's approval. Additive changes (new optional
fields, new ops) are fine; renames and removals are not.

## 1. Guest agent protocol (flint-agent, vsock port 5252)

The guest agent listens on vsock port **5252**. The host reaches it through the
VMM's vsock UDS (see §2). **One operation per connection.**

**Framing:** every message is a frame of `u32` big-endian length followed by that
many bytes of UTF-8 JSON. Maximum frame size is 1 MiB. Binary data is base64 in a
`data` field.

**First frame, client → agent:** a request:

| op | fields | agent replies |
|---|---|---|
| `ping` | – | `{"kind":"pong","version":"0.1.3","uptime_ms":N}` (or with additive `features: [str]`) |
| `exec` | `argv: [str]`, `env?: {k:v}`, `cwd?: str`, `tty?: bool`, `rows?: n`, `cols?: n`, `user?: str` | `{"kind":"started","pid":N}`, then any number of `{"kind":"stdout","data":b64}` / `{"kind":"stderr","data":b64}` (no stderr when `tty`), then `{"kind":"exit","code":N}` or `{"kind":"exit","signal":N}` |
| `read_file` | `path` | `{"kind":"file","mode":N,"size":N}`, then `{"kind":"chunk","data":b64}` frames, then `{"kind":"eof"}` |
| `write_file` | `path`, `mode?: n` (default 0644), `mkdirs?: bool` | `{"kind":"ready"}`; client then sends `{"op":"chunk","data":b64}` frames and `{"op":"eof"}`; agent replies `{"kind":"written","size":N}` |
| `sync` | `unix_time_ns: n`, `entropy: b64` (≥32 bytes), `hostname?: str`, `secrets?: {NAME: value}`, `on_fork?: str`, `env?: {K: V}`, `fork_index?: n`, `parent?: str`, `fork_name?: str` | `{"kind":"synced"}` — sets the guest clock, adds entropy with `RNDADDENTROPY` and forces a CRNG reseed with `RNDRESEEDCRNG` (the reply is only sent after both succeed). `hostname`/`secrets` apply in the same op. Optional fork fields: `env` replaces `/run/flint/env`; `on_fork` runs `/bin/sh -c CMD` after reseed with `FLINT_FORK_INDEX`, `FLINT_VM_NAME` (from `fork_name` or `hostname`) and `FLINT_PARENT` in its environment, plus image defaults, secrets and `/run/flint/env`; a non-zero exit is an error frame (fail-closed restore). Older agents ignore the extra fields — daemons gate on `features`. |
| `configure` | `hostname?: str`, `net?: {ip, gateway, dns: [str]}` (CIDR `ip`) | `{"kind":"configured"}` |
| `shutdown` | `reboot?: bool` | `{"kind":"ok"}` then powers off |
| `spawn` | `argv: [str]`, `env?`, `cwd?`, `user?` | `{"kind":"spawned","pid":N}` — starts argv detached with `setsid`, stdin `/dev/null`, stdout/stderr to `/dev/console` (or `/dev/null` fallback) and closes; no output/exit stream follows. Feature `exec-detach`. |

**During `exec`**, the client may send more frames on the same connection:
`{"op":"stdin","data":b64}`, `{"op":"stdin_close"}`, `{"op":"resize","rows":N,"cols":N}`,
`{"op":"signal","signal":N}`.

**Agent features.** `ping` (and the readiness frame) carries an additive
`features: [str]` list. Current names: `virtiofs-mounts`, `secrets`,
`secrets-status`, `image_exec`, `files`, `tcp_connect`, `rng-reseed`,
`fork-env`, `on-fork`, `exec-detach`. Older agents omit the field; flintd
treats a missing feature as unsupported, fails closed where required, and
hints `flint pull IMAGE --refresh`. During `exec`, the agent streams stdin
frames as they arrive, returns when the main child exits, drains output already
buffered in the pipes, and does not wait for background descendants that
inherited stdout/stderr.

**Raw RNG reseed listener (vsock port 9000, guest → host is 5253).** Newer
agents listen on VSOCK port **9000** for `flint-vmm`'s post-restore push. The
VMM sends exactly 37 bytes: `"VMID"` + version byte `0x01` + 32-byte seed, then
waits for `OK\n`. The agent applies `RNDADDENTROPY` + `RNDRESEEDCRNG` before
acking; old agents have no listener, which is harmless because `sync` on 5252
is authoritative and feature-gated.

**Errors:** any failure is `{"kind":"error","message":"...","code":"ENOENT"|"EACCES"|"EINVAL"|"EIO"|"UNSUPPORTED"}`
and the agent closes the connection.

**Readiness:** after init, the agent writes `FLINT_AGENT_READY v=0.1.3 uptime_ms=N`
to `/dev/console` (or `/dev/kmsg` if no console). The host should not rely on this
line: the authoritative check is a successful `ping`.

**PID 1 duties** (when the agent runs as init, `init=/sbin/flint-agent`): mount
`/proc`, `/sys`, `/dev` (devtmpfs), `/dev/pts`, `/run`, `/tmp`; set hostname from
the kernel cmdline `flint.hostname=`; bring up `lo`; configure `eth0` from the
cmdline `flint.ip=<cidr> flint.gw=<ip> flint.dns=<ip>[,<ip>]` if present; reap
zombies; on SIGTERM / `shutdown`, sync and power off.

**Readiness events (guest → host, vsock port 5253).** After init (once the agent's
listener is bound) and again after every successful `sync`, the agent connects to
host CID 2, port **5253**, sends exactly one frame and closes:
`{"kind":"ready","version":"0.1.3","uptime_ms":N,"boot_id":"<uuid>"}`.
Best effort: up to 5 retries with 100–800 ms backoff; never blocks init. With
`flint-vmm --vsock-uds V` the host listens on `V_5253`. `sync` stays the
authoritative restore/fork signal and `ping` the liveness check. After a restore
the host sends one `sync` with `hostname` instead of a separate `configure`.

**Port forwarding.** `tcp_connect` with `port: n`: the agent connects to
`127.0.0.1:<port>` in the guest, replies `{"kind":"connected"}`, and the vsock
connection becomes a raw bidirectional byte pipe (half-close supported).

**Image config files** (written by flint-image from the OCI config; all optional):
`/etc/flint/env` (one `KEY=VALUE` per line, no quoting; blank and `#` lines ignored;
merged under the request `env`, request wins), `/etc/flint/workdir` (default `cwd`),
`/etc/flint/user` (default user; OCI forms `name`, `uid`, `user:group`, `uid:gid`),
`/etc/flint/cmd.json` (`{"entrypoint":[...],"cmd":[...]}`, unset fields `[]`).

**`image_exec`** (fields `args?`, `env?`, `cwd?`, `tty?`, `rows?`, `cols?`, `user?`): runs
entrypoint + `args` if given, else entrypoint + the image's `cmd` (Docker semantics).
Replies exactly like `exec`. No entrypoint, cmd or args → `EINVAL`.

**Secrets** (workspaces): `sync` takes an optional `secrets: {NAME: value}` — absent
leaves the agent's secret set unchanged, present replaces it (empty clears); applied
before the `synced` reply. `secrets` with `secrets: {NAME: value}` replaces the set
outside a restore and replies `{"kind":"secrets_applied"}`. The agent keeps secrets
in memory as default `exec`/`image_exec` env (request env wins) and mirrors them as
0600 files under `/run/secrets/<NAME>` (tmpfs). flintd clears them before snapshots
and re-injects them on resume; forks get an empty set unless kept explicitly.

**`secrets_status`** (no fields) → `{"kind":"secrets_status","count":N,"files":N}`: the
number of managed secrets the agent holds and the number of entries under
`/run/secrets`. flintd clears secrets and then requires `count == 0 && files == 0`
before snapshotting a VM that has managed secrets (fail closed); agents advertise the
op as the `secrets-status` feature.

## 2. VMM vsock UDS (Firecracker hybrid vsock)

`flint-vmm` exposes guest vsock through a unix socket path `V`:

- **Host → guest port P:** connect to `V`, write `CONNECT P\n`, read `OK <n>\n`, then
  the connection is a raw byte stream to the guest's listener on P. If nothing
  listens, the VMM closes the connection.
- **Guest → host port P:** the VMM connects to the unix socket `V_P` (path with
  `_P` appended) and bridges the stream.

This is Firecracker's protocol, so tools written for Firecracker work unchanged.

## 3. VMM control socket

Line-delimited JSON, one reply line per request line:

| request | reply |
|---|---|
| `{"op":"info"}` | `{"ok":true,"state":"running"|"paused","vcpus":N,"mem_mib":N,"pid":N,"restored_from":str?}` |
| `{"op":"pause"}` / `{"op":"resume"}` | `{"ok":true}` |
| `{"op":"stats"}` | `{"ok":true,"net_rx_bytes":N,"net_tx_bytes":N,"net_open_conns":N,"net_open_flows":N}` (additive; zeros when the NIC is not `--net user`; used by idle detection) |
| `{"op":"snapshot","name":str}` | `{"ok":true,"path":str,"ms":N}` (guest is paused during capture, resumed after) |
| `{"op":"stop"}` | `{"ok":true}`, then the process exits |

ignition's legacy form `{"action":"snapshot"}` stays accepted.
