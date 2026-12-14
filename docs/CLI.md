# flint CLI and daemon

`flint` is the human interface; `flintd` is the daemon that owns VMs. The CLI
auto-starts `flintd` on first use, so `flint run` works with no setup beyond a
kernel and rootfs.

## Quick start

```sh
flint doctor                       # check macOS, chip, signing, assets
flint run                          # boot the default image, open a shell
flint run alpine -- uname -a       # run a command, print output, exit with its code
flint run -d --name web            # boot in the background (detach)
flint ls                           # NAME STATE IMAGE CPUS MEM AGE ID
flint logs web                     # guest console
flint stop web && flint rm web
```

`flint run --timings` prints where a create spent its time (image resolve, disk
clone, DB insert, VMM spawn, VM running event, agent ready, finalize) and the exec
time. A non-`--keep` run removes the VM in the daemon after the exec stream ends,
so the exit code comes back before VMM shutdown.

`flint run IMAGE` with no command runs the image's default command (Entrypoint +
Cmd) — `alpine` drops you into `/bin/sh`, `python:3.12-slim` into a Python REPL —
or a shell when the image defines no command. `flint run -d IMAGE` only boots; use
`flint exec`/`flint shell` afterwards. VMs are removed when the command exits
unless `--keep` is passed. A failed exec/attach keeps the VM so its console can be
inspected.

## Commands

| Command | Notes |
|---|---|
| `run [IMAGE] [-- CMD]` | `-n/--name`, `--cpus`, `-m/--mem 1g`, `-e K=V`, `-p host:guest`, `--net full\|none\|dev\|llm\|allow:<…>`, `--label`, `-t`, `-d`, `--keep` |
| `ls` / `ps` | `--running`, `--filter running\|paused\|stopped\|error` or `--filter label=k=v`, `--json` (array) |
| `exec NAME -- CMD` | streams stdout/stderr, propagates the exit code, `-t` for a TTY, `-w` cwd, `-u` user |
| `shell NAME [-- SHELL]` | interactive PTY, resize forwarded (Ctrl-] detaches) |
| `connect NAME PORT` | raw stdio ↔ guest vsock port (like `nc`); 5252 is flint-agent |
| `cp SRC DST` | `NAME:/path` on exactly one side; files **and directories** (tar over exec) |
| `stop` / `start` / `rm [-f]` | accept names, ids or unique prefixes |
| `pause` / `resume` | hidden; process freeze until the VMM grows pause ops |
| `snapshot NAME [--name S] [--label k=v]` | snapshot a running VM with at most 2 vCPUs (1.0 restore limit; more is refused with a hint). `run --cpus N` is clamped to the host's core count at create, so the guard is on the VM's actual vCPUs; inherits VM labels |
| `snapshots ls [--vm NAME] [--label k=v]` / `inspect KEY` / `rm KEY [--force]` / `prune [--dry-run]` | `KEY` is a name, id or `VM/NAME`; deleting a snapshot with forks needs `--force`; prune removes orphaned records/dirs |
| `fork SOURCE [-n N] [--name X] [--name-prefix P] [--label k=v] [--cpus N] [-m SIZE] [--no-start] [--timings]` | restores in parallel; each clone gets a distinct MAC and a clock/RNG reseed; cpus/memory must match the snapshot; `--timings` prints per-clone copy/insert/spawn/ready/finalize |
| `images import NAME DISK [--label k=v]` / `images rm NAME` | register a prebuilt arm64 ext4 (magic + size validated) as a runnable image |
| `logs NAME [-f] [--tail N] [--vmm]` | guest console; `-f` follows until the VM stops; `--vmm` shows VMM events/diagnostics |
| `pull IMAGE` / `images` | OCI → ext4 with progress bars; images are shared read-only bases, cloned per VM |
| `inspect NAME` | full details, `--json` |
| `info` | versions, host, backend, budget, capabilities, `--json` |
| `events` | SSE stream of state changes, one line per event, `--json`; includes `net.denied` for blocked egress |
| `net log NAME [--since N] [--limit N]` | recent egress decisions (action, protocol, destination, domain, reason, bytes) |
| `net policy NAME [SPEC]` | print the live policy, or replace it (`full`, `none`, `dev`, `llm`, `allow:<…>`, JSON) |
| `daemon status\|start\|stop\|restart\|install\|uninstall` | `install` writes `~/Library/LaunchAgents/com.flint.flintd.plist` |
| `daemon config [ls\|get KEY\|set KEY VALUE]` | `vm_budget`, `kernel`, `rootfs`, `image`, `vmm_bin` |
| `doctor` | ✓/✗ for each prerequisite with a fix line; `--json` |
| `completions bash\|zsh\|fish\|elvish\|powershell` | |

Every read command supports `--json`. Global flags: `--socket PATH`, `--no-color`,
`-q/--quiet`.

## Files

```
~/.flint/
  flintd.sock          API socket (0600)
  flintd.pid           daemon pid
  state.db             SQLite: vms, snapshots, images
  config.json          optional: vm_budget_mib, kernel, rootfs, image, vmm_bin
  logs/flintd.log      daemon log
  kernels/flint-kernel-6.18.67-arm64   pinned guest kernel (auto-fetched)
  assets/             optional legacy/dev flint-agent and vmlinux
  images/              OCI image store: blobs, rootfs.ext4 bases, meta.json
  vms/<id>/
    disk.img           APFS clone of the image base (writable copy)
    console.log        guest console
    vmm.log            VMM diagnostics + machine-readable events
    snapshots/<name>/  vmstate, memory, gic, disk, manifest

/tmp/flint-<uid>/<id>/ # short socket paths (AF_UNIX limit is 104 bytes)
    vsock.sock          Firecracker-style vsock UDS (+ vsock.sock_5253)
    control.sock        line-JSON VMM control
```

## Environment

| Variable | Effect |
|---|---|
| `FLINT_DATA_DIR` | replace `~/.flint` |
| `FLINT_RUN_DIR` | per-VM socket directory (default `/tmp/flint-<uid>`) |
| `FLINT_SOCKET` | API socket path |
| `FLINT_KERNEL` | guest kernel override (default: pinned flint kernel, cached under ~/.flint/kernels) |
| `FLINT_AGENT` | flint-agent binary injected into images |
| `FLINT_ASSETS` | asset directory (default lookup: `<exe>/../share/flint`, then `~/.flint/assets`) |
| `FLINT_IMAGE_STORE` | OCI image store (default ~/.flint/images) |
| `FLINT_NET` | default network mode (user, none, socket_vmnet) |
| `FLINT_NET_SOCKET` | socket_vmnet daemon socket (only for --net socket_vmnet) |
| `FLINT_ROOTFS` | local rootfs for the fake/dev backend |
| `FLINT_IMAGE` | default image name |
| `FLINT_VMM` | `flint-vmm` path |
| `FLINTD` | `flintd` path for auto-start |
| `FLINT_VM_BUDGET_MIB` | total VM memory budget (default 60% of RAM) |
| `FLINT_FAKE_VMM=1` | in-process fake backend (tests, non-Apple hosts) |
| `FLINT_INIT` | guest init (default `/sbin/flint-init`) |
| `FLINT_SHELL` | shell used by `run`/`shell` (default `/bin/sh`) |
| `FLINT_BOOT_TIMEOUT_MS` | readiness timeout (default 15000) |

## API (v1, HTTP/1.1 + JSON over the unix socket)

```
GET  /v1/info                      host, versions, capabilities, budget
GET  /v1/vms                       {"vms": [...]}; `?label=k=v` filters (repeatable)
POST /v1/vms                       create (and boot unless start=false)
GET/DELETE /v1/vms/{key}           ?force=1 to remove a running VM
POST /v1/vms/{key}/start|stop|pause|resume
POST /v1/vms/{key}/exec            streams NDJSON: {"stream":"stdout","data":b64}, {"exit":N}; body may set env/cwd/user/stdin/image_exec
POST /v1/vms/{key}/connect?port=N  HTTP upgrade to a raw bidirectional guest vsock stream
GET  /v1/vms/{key}/shell           HTTP upgrade to a raw bidirectional stream
GET  /v1/vms/{key}/logs            ?follow=1&tail=N
GET/PUT /v1/vms/{key}/files?path=  guest agent file access
POST /v1/vms/{key}/snapshots       {"name": "...", "labels": {...}}
POST /v1/vms/{key}/fork            {"count": N, "name": "...", "name_prefix": "...", "labels": {...}, "cpus": N, "mem_mib": N, "start": true}
                                   → {"vms": [...], "timings": [{name, total_ms, chain_copy_ms, db_insert_ms, spawn_ms, vmm_running_ms, agent_sync_ms, finalize_ms}]}
GET  /v1/snapshots?vm=NAME&label=k=v   list
POST /v1/snapshots/prune           {"dry_run": false} → {"pruned": ["vm/name", ...]}
DELETE /v1/snapshots/{key}?force=1 remove (refuses if live forks use it)
GET  /v1/images                    POST /v1/images/pull[?stream=1] (NDJSON progress)
POST /v1/images/import             {"name": "...", "path": "/host/disk.ext4", "labels": {...}}
GET  /v1/events                    SSE
POST /v1/shutdown                  graceful daemon exit
```

Errors are `{"error": "...", "code": "...", "hint": "..."}` with a 4xx/5xx status.
The CLI prints the error and hint as two lines and exits non-zero.

### Event schema (`GET /v1/events`, SSE)

One JSON object per `data:` line:

```json
{"seq":42,"at_ms":1797...,"kind":"vm.ready","vm_id":"ab12...","vm_name":"web",
 "state":"running","message":"ready in 287 ms","labels":{"suite":"e2e"},"snapshot":null}
```

| `kind` | when |
|---|---|
| `vm.created` | a new VM record (cold boot or `--no-start`) |
| `vm.starting` | boot started |
| `vm.ready` | guest+agent ready, adoption after restart, resume |
| `vm.stopped` | stopped by user or reconciled after a daemon restart |
| `vm.exited` | the VM process exited on its own (`state: stopped`, message has the code) |
| `vm.removed` | record and files deleted |
| `vm.forked` | a clone was created from a snapshot (`snapshot` names it) |
| `vm.error` | boot/forward failure (see `last_error`) |
| `vm.state` | pause/resume transitions |
| `snapshot.created` / `snapshot.removed` | snapshot lifecycle (`snapshot` field) |
| `daemon` | daemon notes |

`labels` mirrors the VM's labels; `vm_id`/`vm_name` are stable so supervisors can
join on them. List commands print a plain array under `--json`.

## Testing

```sh
cargo test -p flint-api -p flint-client -p flintd -p flint
```

All of it runs on any host with the fake backend; the process backend needs
macOS 15+ on Apple silicon and a signed `flint-vmm`.

## Known limits

- `POST /v1/vms` and `flint run` share one network default: the daemon config's
  `net` (`user` out of the box). Imported disks get the same virtio-net device as
  OCI images; an imported disk keeps its baked `/sbin/flint-agent`, so rebuild it
  with a current agent to pick up guest-side fixes.
- Guest port forwards (`-p`) are implemented in flintd with a vsock TCP forwarder
  (`127.0.0.1:HOST` → guest port), not the VMM's NAT port mappings; both work, the
  forwarder is what `flint run -p` uses. Forks start without forwards so restores
  never contend for a host port.
- Snapshots are full memory+disk images; dirty-tracked diff snapshots are not
  exposed yet.
- No TCP listener/bearer token yet (unix socket only).
- `cp` needs `tar` in the guest for directories (busybox tar is enough).
- Fork vCPUs/memory are fixed by the snapshot in 1.0 (mismatched overrides are refused).
