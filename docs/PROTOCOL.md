# flintvm protocols (v1 contract)

Changing anything here needs the lead's approval. Additive changes (new optional
fields, new ops) are fine; renames and removals are not.

flint was renamed to flintvm in 0.2.0 (binaries `flintvm`, `flintvmd`,
`flintvm-vmm`; socket `~/.flintvm/flintvmd.sock`). The protocols did not change:
the guest agent keeps its name (`flint-agent`, `/sbin/flint-agent`), guest paths
(`/run/flint/…`, `/run/secrets`), the `FLINT_AGENT_READY` console marker, the
`flint-connect`/`flint-shell` upgrade tokens and the `flint.*` label keys stay
as they are.

## 1. Guest agent protocol (flint-agent, vsock port 5252)

The guest agent listens on vsock port **5252**. The host reaches it through the
VMM's vsock UDS (see §2). **One operation per connection.**

**Framing:** every message is a frame of `u32` big-endian length followed by that
many bytes of UTF-8 JSON. Maximum frame size is 1 MiB. Binary data is base64 in a
`data` field.

**First frame, client → agent:** a request:

| op | fields | agent replies |
|---|---|---|
| `ping` | – | `{"kind":"pong","version":"0.3.11","uptime_ms":N}` (or with additive `features: [str]`, and from `grow-root` agents `root_bytes: n` / `root_error: str`) |
| `exec` | `argv: [str]`, `env?: {k:v}`, `cwd?: str`, `tty?: bool`, `rows?: n`, `cols?: n`, `user?: str` | `{"kind":"started","pid":N}`, then any number of `{"kind":"stdout","data":b64}` / `{"kind":"stderr","data":b64}` (no stderr when `tty`), then `{"kind":"exit","code":N}` or `{"kind":"exit","signal":N}` |
| `read_file` | `path` | `{"kind":"file","mode":N,"size":N}`, then `{"kind":"chunk","data":b64}` frames, then `{"kind":"eof"}` |
| `write_file` | `path`, `mode?: n` (default 0644), `mkdirs?: bool` | `{"kind":"ready"}`; client then sends `{"op":"chunk","data":b64}` frames and `{"op":"eof"}`; agent replies `{"kind":"written","size":N}` |
| `service_start` | `argv: [str]`, `env?: {k:v}`, `cwd?: str`, `user?: str`, `restart?: "no"\|"on-failure"\|"always"` (default `no`), `stop_signal?: str` | `{"kind":"service_started","pid":N}` (pid omitted if the initial start failed; `service_status` then reports `exited(127)` with `error`) |
| `service_status` | – | `{"kind":"service_status","state":"none"\|"running"\|"exited","pid"?:N,"exit_code"?:N,"signal"?:N,"restarts":N,"error"?:str}` |
| `sync` | `unix_time_ns: n`, `entropy: b64` (≥32 bytes), `hostname?: str`, `secrets?: {NAME: value}`, `on_fork?: str`, `env?: {K: V}`, `fork_index?: n`, `parent?: str`, `fork_name?: str` | `{"kind":"synced"}` — sets the guest clock, adds entropy with `RNDADDENTROPY` and forces a CRNG reseed with `RNDRESEEDCRNG` (the reply is only sent after both succeed). `hostname`/`secrets` apply in the same op. Optional fork fields: `env` replaces `/run/flint/env`; `on_fork` runs `/bin/sh -c CMD` after reseed with `FLINTVM_FORK_INDEX`, `FLINTVM_VM_NAME` (from `fork_name` or `hostname`) and `FLINTVM_PARENT` in its environment (also under the older `FLINT_*` names, kept for existing hooks), plus image defaults, secrets and `/run/flint/env`; a non-zero exit is an error frame (fail-closed restore). Older agents ignore the extra fields — daemons gate on `features`. |
| `configure` | `hostname?: str`, `net?: {ip, gateway, dns: [str]}` (CIDR `ip`) | `{"kind":"configured"}` |
| `shutdown` | `reboot?: bool` | `{"kind":"ok"}` then powers off |
| `spawn` | `argv: [str]`, `env?`, `cwd?`, `user?` | `{"kind":"spawned","pid":N}` — starts argv detached with `setsid`, stdin `/dev/null`, stdout/stderr to `/dev/console` (or `/dev/null` fallback) and closes; no output/exit stream follows. Feature `exec-detach`. |

**During `exec`**, the client may send more frames on the same connection:
`{"op":"stdin","data":b64}`, `{"op":"stdin_close"}`, `{"op":"resize","rows":N,"cols":N}`,
`{"op":"signal","signal":N}`.

**Agent features.** `ping` (and the readiness frame) carries an additive
`features: [str]` list. Current names: `virtiofs-mounts`, `secrets`,
`secrets-status`, `image_exec`, `files`, `tcp_connect`, `rng-reseed`,
`fork-env`, `on-fork`, `exec-detach`, `grow-root`. Older agents omit the field; flintvmd
treats a missing feature as unsupported, fails closed where required, and
hints `flintvm pull IMAGE --refresh`.

**Growing the root filesystem (`grow-root`).** A VM created with `disk_gib`
gets its disk clone extended (sparse) to that size before it boots. As init,
right after mounting `/proc`, `/sys` and `/dev`, the agent compares the root
block device's size (`/sys/dev/block/MAJ:MIN/size`) with the ext4 superblock
and, when the device is at least 16 MiB larger, grows the mounted filesystem
online with `EXT4_IOC_RESIZE_FS` (no `resize2fs` in the image). `pong` then
reports `root_bytes` (the filesystem size) or `root_error`. After a cold boot
of a `disk_gib` VM, flintvmd requires the feature and a `root_bytes` within
64 MiB of the disk; otherwise the VM is stopped and the create fails with the
reason (an older agent: rebuild the image). Restores and forks keep their
snapshot's disk and skip the check. During `exec`, the agent streams stdin
frames as they arrive, returns when the main child exits, drains output already
buffered in the pipes, and does not wait for background descendants that
inherited stdout/stderr. Every process the agent starts (`exec`,
detached `exec`, the service, `on_fork`) gets only stdin, stdout and stderr;
no agent descriptor is inherited.

**Raw RNG reseed listener (vsock port 9000, guest → host is 5253).** Newer
agents listen on VSOCK port **9000** for `flintvm-vmm`'s post-restore push. The
VMM sends exactly 37 bytes: `"VMID"` + version byte `0x01` + 32-byte seed, then
waits for `OK\n`. The agent applies `RNDADDENTROPY` + `RNDRESEEDCRNG` before
acking; old agents have no listener, which is harmless because `sync` on 5252
is authoritative and feature-gated.

**Errors:** any failure is `{"kind":"error","message":"...","code":"ENOENT"|"EACCES"|"EINVAL"|"EIO"|"UNSUPPORTED"}`
and the agent closes the connection.

**Readiness:** after init, the agent writes `FLINT_AGENT_READY v=0.3.11 uptime_ms=N`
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
`{"kind":"ready","version":"0.3.11","uptime_ms":N,"boot_id":"<uuid>"}`.
Best effort: up to 5 retries with 100–800 ms backoff; never blocks init. With
`flintvm-vmm --vsock-uds V` the host listens on `V_5253`. `sync` stays the
authoritative restore/fork signal and `ping` the liveness check. After a restore
the host sends one `sync` with `hostname` instead of a separate `configure`.

**Port forwarding.** `tcp_connect` with `port: n`: the agent connects to
`127.0.0.1:<port>` in the guest, replies `{"kind":"connected"}`, and the vsock
connection becomes a raw bidirectional byte pipe (half-close supported).

Live host port changes (`flintvm port add/rm` and the API `POST
/v1/vms/{key}/ports` / `DELETE /v1/vms/{key}/ports/{host}`) are daemon-managed:
flintvmd opens or closes its host listener and uses this same `tcp_connect` op
for each accepted connection, so no new guest-agent or VMM control op is
required. The host listener binds `127.0.0.1` unless the API/CLI supplies an
explicit IPv4 bind address; fork `HOST+:GUEST` expansion is CLI/daemon API
behavior and never crosses the agent or VMM wire protocols.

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
0600 files under `/run/secrets/<NAME>` (tmpfs). flintvmd clears them before snapshots
and re-injects them on resume; forks get an empty set unless kept explicitly.

**`secrets_status`** (no fields) → `{"kind":"secrets_status","count":N,"files":N}`: the
number of managed secrets the agent holds and the number of entries under
`/run/secrets`. flintvmd clears secrets and then requires `count == 0 && files == 0`
before snapshotting a VM that has managed secrets (fail closed); agents advertise the
op as the `secrets-status` feature.

**`service_start` / `service_status`** supervise the VM's main service (the image
`ENTRYPOINT` + `CMD` for `flintvm run -d`). `service_start` runs `argv` as a child of
PID 1 with the image defaults (`/etc/flint/{env,workdir,user}`, overridden by the
request fields), redirects stdout/stderr to the guest console, and resolves `user`
via `/etc/passwd` and `/etc/group`. `restart` controls supervision: `no` (default)
reports the exit and stops, `on-failure` restarts non-zero/signal exits,
`always` restarts all exits (100 ms → 1 s backoff). A signal death reports
`exit_code = 128 + signal` and `signal`; `restarts` counts supervisor restarts.
On `shutdown`/poweroff the agent sends `stop_signal` (default `SIGTERM`) to the
service process group before syncing and powering off. Supervision state lives
in guest memory, so snapshot restore/fork resumes a running service and its
supervisor. `service_status` returns `state: "none"` before any start, or
`"running"` / `"exited"` with the fields above. Agents advertise these ops as
the `service` feature (alongside `virtiofs-mounts`, `secrets`,
`secrets-status`, `image_exec`, `files`, `tcp_connect`); hosts must check the
feature from `ping` and tell the user to rebuild older images
(`flintvm pull IMAGE --refresh`).

## 2. VMM vsock UDS (Firecracker hybrid vsock)

`flintvm-vmm` exposes guest vsock through a unix socket path `V`:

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
| `{"op":"net_directory","members":[{"name":str,"aliases":[str],"ip":str,"peer_sock":str,"udp_sock":str}]}` | `{"ok":true,"members":N}` — replaces the live named-network peer directory (additive; requires `--net-config`; other agents/old VMMs may reply `{"ok":false,"error":...}`) |
| `{"op":"snapshot","name":str}` | `{"ok":true,"path":str,"ms":N}` (guest is paused during capture, resumed after) |
| `{"op":"stop"}` | `{"ok":true}`, then the process exits |

ignition's legacy form `{"action":"snapshot"}` stays accepted.

The existing named-network-related control ops `{"op":"net_policy"}` /
`{"op":"net_log"}` are unchanged (see `docs/NETWORKING.md`).

## 4. VMM `--net-config` (named-network membership, additive)

`flintvm-vmm` accepts an optional `--net-config <path>` JSON file (also accepted
as `"net_config"` in a `--config` file) written by flintvmd before each
boot/restore when the VM is attached to a named network:

```json
{
  "network": "app",
  "name": "db",
  "aliases": ["database"],
  "ip": "10.89.1.2",
  "prefix_len": 24,
  "peer_sock": "/path/to/run/<vm-id>/peer.sock",
  "udp_sock": "/path/to/run/<vm-id>/udp.sock",
  "members": [
    {"name": "web", "aliases": [], "ip": "10.89.1.3",
     "peer_sock": "/path/to/run/<other-id>/peer.sock",
     "udp_sock": "/path/to/run/<other-id>/udp.sock"}
  ]
}
```

Semantics:

- The guest NIC stays on its private `10.0.2.15/24` (gateway `10.0.2.2`, DNS
  `10.0.2.3`); `ip` is this VMM's gateway-side overlay address in
  `10.89.0.0/16`. The VMM answers DNS for its own name/aliases (`127.0.0.1`)
  and live `members` with local `A` records, and replaces the directory on each
  `net_directory` control op. `members` lists the other running members of the
  same network.
- Same-network TCP: on a guest connect to a member overlay `ip:port`, the source
  VMM connects to that member's `peer_sock` AF_UNIX stream and writes one JSON
  line `{"src_ip":str,"src_port":n,"dst_ip":str,"dst_port":n}\n`; the target
  validates `dst_ip` is itself and `src_ip` is a live member of its network,
  replies `{"ok":true}\n` (or `{"ok":false,"error":str}\n`), connects into its
  own guest from the peer overlay IP/port, and the socket becomes a raw
  bidirectional byte pipe.
- Same-network UDP: an AF_UNIX datagram to the member's `udp_sock` has a
  16-byte header `FLNU` + big-endian src IPv4 + dst IPv4 + src port u16 + dst
  port u16 followed by the payload (≤1472 bytes, unfragmented IPv4 UDP).
- Any `10.89.0.0/16` destination not present in the VM's directory is refused
  before egress policy (TCP RST, UDP ICMP administratively prohibited); peer
  destinations are exempt from the egress policy. Peers are allowed even when
  the CLI policy is `none`/an allowlist; plain `--net none` without a named
  network keeps the VMM `--net none` (no NIC) behavior.
- Without `--net-config`, the VMM behaves exactly as before (private
  `10.0.2.0/24` only, no overlay).

## 5. Daemon API additions (v1, additive)

Named networks add these HTTP endpoints over the existing `~/.flintvm/flintvmd.sock`:

| endpoint | body / response |
|---|---|
| `GET /v1/networks` | `{"networks":[{name, subnet, created_at_ms, vms:[str]}]}` |
| `POST /v1/networks` | request `{"name": str}` (strict body; unknown fields → 400 `bad_request`) → 201 `NetworkInfo` |
| `GET /v1/networks/{name}` | `NetworkInfo` (409/404 semantics: 404 if missing) |
| `DELETE /v1/networks/{name}` | 204; 409 while any VM or snapshot references it |

Additive fields (all optional on requests; omitted = old behavior; request
bodies are strict and reject unknown fields via `ApiJson` / `deny_unknown_fields`,
including nested `ports`, `volumes`, `mounts`, `config` objects):

| type | new fields |
|---|---|
| `CreateVmRequest` | `network?: str`, `aliases?: [str]`, `disk_gib?: n` (grow the disk; 1-4096, never below the image's; see `grow-root` in §1) |
| `ForkRequest` | `network?: str`, `aliases?: [str]`, `disk_gib?: n` (must equal the snapshot's) |
| `WorkspaceCreateRequest` | `network?: str`, `aliases?: [str]`, `disk_gib?: n` |
| `WorkspaceForkRequest` | `network?: str`, `aliases?: [str]` |
| `VmInfo` | `network?: str`, `network_ip?: str` (`10.89.N.x`), `aliases: [str]` (default `[]`), `disk_gib?: n` (as created; clones keep it) |
| `SnapshotInfo` | `network?: str` (the source VM's network; forks inherit it), `disk_gib?: n` |
| `WorkspaceInfo` | `network?: str` |

`--alias`/`aliases` require a named network and are unique within the network
(against VM names and other aliases); a fork inherits the snapshot/workspace
network unless `network` is supplied. Response types stay lenient on unknown
fields for forward-compatible clients; request-only and nested request types are
validated strictly. `--net none` without `network` remains "no NIC"; with
`network` it is accepted as policy `none` on the userspace NIC (same-network
peers only).

## 6. Restricted listener for plugins (milestone 3)

Plugins never see `flintvmd.sock`. flintvmd serves a second socket beside it,
`flintvmd-plugins.sock` (mode 0600), that speaks a small, owner-scoped subset
of the API. Access is by capability: the plugin's launcher (`flintvm plugin
launch`, see [plugins.md](plugins.md#7-running-under-flintvm-the-plugin-channel))
mints a session on the main socket, connects to the restricted socket,
presents the token, and hands the connected socket to the plugin's declared
flintvmd service with `SCM_RIGHTS`.

### Main-socket administration (the local user and `flintvm plugin`)

| endpoint | body / response |
|---|---|
| `POST /v1/plugins/sessions` | `PluginSessionRequest{installation, plugin, release, service, grants: PluginGrants, ttl_secs?}` → `PluginSession{token, socket, expires_in}`. TTL default 600 s, max 3600 s. Grants are validated (closed operation and event lists, no vsock 5252, loopback forwards, presets `none`/`dev`/`llm`, images as `alias → sha256`) |
| `DELETE /v1/plugins/{installation}/sessions` | `{"revoked": n}`: ends every session of the installation and closes its open connections and streams |
| `GET /v1/plugins/sessions[?installation=]` | `PluginSessionList{sessions: [PluginSessionInfo{installation, plugin, service, release, expires_in, connections_open, connections_total}]}`: live sessions, for `plugin status` and `doctor` |
| `POST /v1/vms/import` | `VmImportRequest{data_dir, image_store?, vms, owner?}` → `VmImportResponse{imported: [ImportedVm{source_id, id, name, snapshots, image, image_copied, kernel}], notes}`. Moves stopped VMs from another flint 0.1/flintvm 0.2 data directory (see below) |
| `POST /v1/plugins/images` | `PluginImageRequest{installation, alias, path, sha256}` → `ImageInfo`. Verifies the SHA-256, imports as `plugin.<tag>.<alias>.<sha12>` with labels `flint.owner`, `flint.plugin_image`, `flint.digest` |
| `POST /v1/plugins/{installation}/adopt` | `PluginAdoptRequest{vms}` → `PluginAdoptResponse{adopted, snapshots}`. Stamps unowned, non-workspace VMs and their snapshots; never moves a VM between installations |

`<tag>` is `flint_api::plugin_tag(installation)` (8 hex). Images are only
registered by `flintvm plugin install`/`upgrade` from the verified release;
a plugin can't import anything.

### Cross-store import

`POST /v1/vms/import` refuses (409) while the source store's daemon answers
on any `*.sock` in it or its pid file names a live process, while a VMM runs
from its `vms/`, and for VMs that aren't `stopped`/`error`, workspace VMs,
VMs whose source row already has `flint.moved_to`, and IDs or names that
exist here. Each VM is atomic: its directory is cloned into a staging
directory, paths are rewritten (VM directory, data directory, 0.1
`share/flint/` → `share/flintvm/`) in its rows, JSON metadata and
symlinks, the image base is copied if missing (OCI image store only), the
kernel is reused if byte-identical to one here or else copied to
`kernels/imported-<sha12>`, and the VM and snapshot rows are inserted in one
transaction, with `owner` stamped as `flint.owner` if given. Then the source
rows get `flint.moved_to=<data dir>` (and `last_error` says so); if that
fails, the import of that VM is undone. The source `state.db` is only read
from a private copy until then. VMs before a failed one stay imported.

### Handshake

```text
→ FLINTVM-CAP <token>\n
← OK <seconds left>\n          then HTTP/1.1 on the same connection
← DENIED\n                     unknown, expired or revoked token; the socket closes
```

The line must arrive within 30 s. A connection is bound to its session. When
the session is **revoked** (removal, logout, upgrade, daemon restart), the
connection and anything upgraded or streamed on it close at once, and
requests get 401 `capability_revoked`. When it **expires**, new handshakes
are refused, event streams and upgraded tunnels end, and a connection still
finishes what it was opened for: the request in flight, or its first request
if that hasn't arrived yet (under heavy load a plugin can be slow to send
it), within 5 minutes; then it closes. flintvmd logs every connection it
closes without an answer, with the reason. The launcher keeps its own copy of
each connection it passes until the plugin's next frame on the channel (or
5 s): closing it right after `sendmsg` let macOS's in-flight descriptor GC
flush the socket while the plugin was receiving it (the plugin read EOF at
once). So flintvmd sees a plugin close a connection only once the launcher
has let go of its copy too. The launcher opens one connection
per `daemon` request (one HTTP request or one upgrade) and renews its session
5 minutes before expiry.

### Ownership

Everything a session creates carries the reserved label
`flint.owner=<installation>`: VMs on create and fork, snapshots (inherited
from the VM), registered images. The label is never shown to the plugin, and
the main API refuses it in create, fork, snapshot and image import
(400 `bad_request`, "reserved"). Plugin VM names are stored as
`plugin.<tag>.<name>`; the restricted listener shows and accepts `<name>`,
and the main API refuses new `plugin.` names. A local fork of a plugin's
snapshot is local (the owner is not inherited). Moving existing VMs into a
plugin is explicit (`flintvm plugin adopt`), never implicit.

Lookups (IDs, ID prefixes, names, `VM/SNAPSHOT` keys, `?vm=`, `parent`)
resolve among the caller's own objects only. Anything else, including
another installation's or the local user's objects, gets exactly the
response a key that matches nothing gets (404 `not_found`). Label filters
apply within the owned set.

### Routes

Every route maps to a manifest operation; an ungranted one is 403
`forbidden`. Any other path is 404 or 405.

| route | operation | restrictions |
|---|---|---|
| `GET /v1/health` | `health` | `{ok, plugin, service, expires_in}`; no daemon version or host details |
| `GET /v1/vms`, `GET /v1/vms/{key}` | `vm.list`, `vm.inspect` | owned only; `flint.*` labels hidden |
| `POST /v1/vms` | `vm.create` | see below |
| `POST /v1/vms/{key}/start`, `/stop`; `DELETE /v1/vms/{key}` | `vm.start`, `vm.stop`, `vm.remove` | start re-checks memory quota |
| `GET /v1/vms/{key}/logs` | `vm.logs` | console only; `source=vmm` is 403 |
| `POST /v1/vms/{key}/exec` | `vm.exec` | as the main API |
| `GET`/`PUT /v1/vms/{key}/files` | `vm.files.read`/`write` | guest paths only |
| `GET /v1/snapshots[?vm=]`, `GET`/`DELETE /v1/snapshots/{key}`, `POST /v1/vms/{key}/snapshots` | `snapshot.list`/`create`/`remove` | no `flint.*` labels |
| `POST /v1/vms/{key}/fork` | `vm.fork` | clones are owned; counted against quota |
| `POST /v1/vms/{key}/connect?port=N` (`Upgrade: flint-connect`) | `guest.connect` | `N` in `guest_vsock_ports`; 5252 never |
| `POST /v1/vms/{key}/tcp?port=N` (`Upgrade: flint-tcp`) | `guest.tcp` | `N` in `guest_tcp_ports`; the daemon opens the guest TCP connection through flint-agent and pipes it |
| `GET /v1/events` | `events.read` | SSE of `ScopedEvent` |

**Create** (`CreateVmRequest`, strictly parsed) refuses with 403 `forbidden`:
`kernel`, `rootfs`, `volumes` (host mounts), `network`, `aliases`, `flint.*`
labels, an egress (`net`) outside the granted presets (`full` and `allow:` are
never grantable), and ports that aren't loopback or whose guest port isn't
declared in `forward`. `image` must be a granted alias whose digest is
registered for this installation (else 404). Omitted `image`, `net` and `env`
take `[flintvmd.defaults]`. `host: 0` (`auto`) picks a free loopback port.

**Quotas** (`max_vms`, `max_cpus_per_vm`, `max_total_mem_mib`) are checked
under a per-installation lock at create, start and fork: 409
`quota_exceeded`. Every owned VM counts toward `max_vms`; only running ones
hold memory. Other installations' and local usage don't count. Disks: a create without
`disk_gib` gets `default_disk_gib`; anything above `max_disk_gib` (else the
default) is 409 `quota_exceeded`, and a plugin with neither may not ask for
a size (403). Grants carry them as `max_disk_gib` / `default_disk_gib`.

**Host ports** (`host_ports: [u16]` in the grants, at most 16): a create's
policy becomes its egress plus `,host:PORT` per declared port
(`dev,host:11435`), visible as `VmInfo.net`; the gateway then allows TCP to
`10.0.2.2:PORT` and nothing else on the host. A request can't name host ports
itself (`net` must be a granted preset). Start and fork refuse (403) a VM or
snapshot whose policy names a port the current grants don't.

**Events** are `ScopedEvent{seq, at_ms, kind, vm_id, vm_name?, state?}`:
owned VMs only, kinds limited to the grant (`vm.created`, `vm.ready`,
`vm.stopped`, `vm.removed`, `vm.error`), `seq` counted per subscription,
no labels or messages. The stream ends when the session does; subscribers
reconnect and reconcile with `GET /v1/vms`.
