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

`flint run` removes the VM when the command exits unless `--keep` is passed. If a
command cannot be run (for example the bootstrap image has no guest agent), the VM
is kept so its console can be inspected.

## Commands

| Command | Notes |
|---|---|
| `run [IMAGE] [-- CMD]` | `-n/--name`, `--cpus`, `-m/--mem 1g`, `-e K=V`, `-p host:guest`, `--label`, `-t`, `-d`, `--keep` |
| `ls` / `ps` | `--running`, `--filter running\|paused\|stopped\|error`, `--json` |
| `exec NAME -- CMD` | streams stdout/stderr, propagates the exit code, `-t` for a TTY, `-w` for cwd |
| `shell NAME [-- SHELL]` | interactive PTY (Ctrl-] detaches) |
| `cp SRC DST` | `NAME:/path` on exactly one side; files only |
| `stop` / `start` / `rm [-f]` | accept names, ids or unique prefixes |
| `pause` / `resume` | hidden; process freeze until the VMM grows pause ops |
| `snapshot NAME [--name S]` | snapshot a running VM |
| `snapshots ls [--vm NAME]` / `snapshots rm KEY` | `KEY` is a name, id or `VM/NAME` |
| `fork SOURCE [-n N] [--name X] [--no-start]` | fork a snapshot, or a VM's latest snapshot |
| `logs NAME [-f] [--tail N]` | console log; `-f` follows until the VM stops |
| `pull IMAGE` / `images` | local dev store resolves the configured image |
| `inspect NAME` | full details, `--json` |
| `info` | versions, host, backend, budget, capabilities, `--json` |
| `events` | SSE stream of state changes, one line per event, `--json` |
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
  vms/<id>/
    disk.img           APFS clone of the image rootfs
    console.log        VMM diagnostics + guest console
    control.sock       line-JSON VMM control
    vsock.sock         Firecracker-style vsock UDS
    snapshots/<name>/  vmstate, memory, gic, disk, manifest
```

## Environment

| Variable | Effect |
|---|---|
| `FLINT_DATA_DIR` | replace `~/.flint` |
| `FLINT_SOCKET` | API socket path |
| `FLINT_KERNEL`, `FLINT_ROOTFS` | local dev image assets |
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
GET  /v1/vms                       {"vms": [...]}
POST /v1/vms                       create (and boot unless start=false)
GET/DELETE /v1/vms/{key}           ?force=1 to remove a running VM
POST /v1/vms/{key}/start|stop|pause|resume
POST /v1/vms/{key}/exec            streams NDJSON: {"stream":"stdout","data":b64}, {"exit":N}
GET  /v1/vms/{key}/shell           HTTP upgrade to a raw bidirectional stream
GET  /v1/vms/{key}/logs            ?follow=1&tail=N
GET/PUT /v1/vms/{key}/files?path=  guest agent file access
POST /v1/vms/{key}/snapshots       {"name": "..."}
POST /v1/vms/{key}/fork            {"count": N, "name": "...", "start": true}
GET  /v1/snapshots?vm=NAME         list; DELETE /v1/snapshots/{key}
GET  /v1/images                    POST /v1/images/pull
GET  /v1/events                    SSE
POST /v1/shutdown                  graceful daemon exit
```

Errors are `{"error": "...", "code": "...", "hint": "..."}` with a 4xx/5xx status.
The CLI prints the error and hint as two lines and exits non-zero.

## Testing

```sh
cargo test -p flint-api -p flint-client -p flintd -p flint
```

All of it runs on any host with the fake backend; the process backend needs
macOS 15+ on Apple silicon and a signed `flint-vmm`.

## Known limits

- `exec`, `shell`, `cp` need a guest image with `flint-agent`; the bootstrap/spike
  image only answers `ping` on vsock port 1024.
- Interactive terminals are not resized after attach (no SIGWINCH protocol yet).
- `cp` copies single files, not directories.
- The local image store serves one configured image until `flint-image` lands.
- `pause` freezes the VMM process until the VMM implements the pause op.
- No TCP listener/bearer token yet (unix socket only).
