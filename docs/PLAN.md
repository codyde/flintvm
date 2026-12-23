# flintvm: plan and architecture (MVP cycle)

flintvm is an open-source (Apache-2.0) Rust microVM runtime for Apple silicon Macs:
Firecracker-style ARM64 Linux microVMs with sub-second boot, millisecond
snapshot restore and copy-on-write forks, and a developer experience that makes
`flintvm run alpine` feel like `docker run`. It must be useful on its own.
Hatchway integration lives in hatchway's repo (a driver that uses flintvm's public
API); flintvm never depends on hatchway code.

## Principles

1. **DX first.** Every feature ships with a CLI path that a new user can discover
   from `--help`, clear errors that say what to do next, and a docs example.
2. **Own the VMM.** We run our own Hypervisor.framework (HVF) VMM. Virtualization.framework
   is not used: its snapshots need an unlocked screen.
3. **Measured claims only.** Numbers in docs and on the feed come from the M1 testbed.
4. **Small, reviewable changes.** Each lane works on its own branch; the lead merges.

## Architecture

```
flintvm (CLI) ──HTTP/JSON over ~/.flintvm/flintvmd.sock──▶ flintvmd (daemon)
                                                       │ SQLite state, image store,
                                                       │ VM lifecycle, warm pools, events
                                                       ▼
                                   one flintvm-vmm process per VM (HVF allows one VM per process)
                                     ├─ control socket: pause, resume, snapshot, stop, info
                                     ├─ vsock UDS (Firecracker hybrid-vsock protocol, both directions)
                                     ├─ console log file
                                     └─ HVF: vCPUs, in-kernel GICv3, virtio-mmio blk/net/vsock/rng/balloon
                                                       ▼
                                   guest: Linux 6.x arm64 + flint-agent (PID 1 helper, vsock port 5252)
```

### Crates (Cargo workspace at repo root)

| Crate | Purpose |
|---|---|
| `crates/hvf`, `arch`, `devices`, `vmm` | VMM core, imported from ignition (Apache-2.0, HVF layer from libkrun). Keep attribution in `NOTICE` and file headers. |
| `crates/flint-vmm` | The per-VM binary: JSON config in, control socket, vsock UDS, snapshot/restore/clone. |
| `crates/flint-agent` | Guest agent (static aarch64-musl): exec with stdout/stderr/exit code and PTY, file read/write, readiness, clock/RNG reseed after restore. Separate workspace (cross target). |
| `crates/flint-api` | Shared API types (serde) for flintvmd's HTTP API and agent protocol. |
| `crates/flintd` | Daemon: API server on a unix socket, SQLite state, image store, lifecycle, pools, event stream. |
| `crates/flint` | CLI. Auto-starts flintvmd. Human output by default, `--json` everywhere. |
| `crates/flint-client` | Rust client for flintvmd (used by the CLI and third parties, e.g. hatchway's driver). |
| `images/` | Kernel config + build script, rootfs builder (OCI image → ext4). |

### Key interfaces

- **flintvm-vmm config** (`flintvm-vmm --config vm.json`), Firecracker-flavoured:
  `{ "kernel": path, "cmdline": str, "rootfs": path, "vcpus": n, "mem_mib": n,
  "vsock_uds": path, "control": path, "console_log": path, "net": {...}?,
  "restore_from": snapshot_dir? }`
- **Control socket**: line-delimited JSON requests `{"op":"pause"}`, `resume`,
  `snapshot {"dir":...}`, `stop`, `info`. One JSON reply per request.
- **vsock UDS**: host→guest: connect to `vsock_uds`, send `CONNECT <port>\n`, read
  `OK <hostport>\n`, then stream. Guest→host port P: VMM connects to `<vsock_uds>_<P>`.
  This is Firecracker's protocol, so existing Firecracker tooling (and hatchway's vmd
  code) speaks it unchanged.
- **Snapshot dir**: `vm.json` (config), `cpu.json`, `gic.bin`, `devices.json`, `mem`
  (raw guest RAM). Restore maps `mem` with `MAP_PRIVATE` so clones share pages.
  Snapshots record a host fingerprint (macOS build, chip); a mismatch means cold boot.
- **flint-agent protocol** on vsock port 5252: length-prefixed JSON frames
  (request id, op, payload; streamed stdout/stderr chunks; exit). Details in
  `crates/flint-api`.
- **flintvmd API**: REST + JSON on `~/.flintvm/flintvmd.sock`:
  `GET/POST /v1/vms`, `GET/DELETE /v1/vms/{id}`, `POST /v1/vms/{id}/{start,stop,pause,resume}`,
  `POST /v1/vms/{id}/exec` (streams), `POST /v1/vms/{id}/snapshots`, `POST /v1/vms/{id}/fork`,
  `GET /v1/images`, `POST /v1/images/pull`, `GET /v1/events` (SSE), `GET /v1/info`
  (capabilities, host fingerprint, versions). Optional TCP listener with a bearer token.

### Target CLI (DX contract)

```
flintvm run [IMAGE] [-- CMD]       # create + boot + (attach shell | run CMD and exit); IMAGE defaults to alpine
flintvm ls                          # table: NAME  STATE  IMAGE  CPUS  MEM  AGE
flintvm exec NAME -- CMD            # stream output, propagate exit code
flintvm shell NAME                  # interactive PTY
flintvm cp SRC DST                  # NAME:/path on either side
flintvm stop|start|rm NAME
flintvm snapshot NAME [--name S]    # save; flintvm snapshots ls
flintvm fork NAME|SNAPSHOT [-n N]   # N clones from a snapshot in milliseconds
flintvm pull IMAGE                  # OCI image → flintvm rootfs
flintvm logs NAME [-f]              # console log
flintvm doctor                      # checks macOS version, chip, entitlement/signing, disk, assets
flintvm daemon status|install|uninstall
```

## Testbed

M1 Pro, 8 cores, 16 GiB, macOS 27.2.1, reached with `tools/m1 '<cmd>'` (runs the
command in zsh on the Mac through Rex, prints output and `[exit N]`). Use
`tools/m1-sync <lane>` to copy your worktree to `~/flint/work/<lane>` on the Mac.
Rust: the helper puts the rustup toolchain first on PATH. Binaries that use HVF must be
signed: `codesign -s - -f --entitlements flint.entitlements <bin>`.
The Mac is shared: keep at most one `cargo build` per lane at a time, keep VMs
under 1 GiB unless a test needs more, and clean up VMs you start.

## Phases

1. **Foundation (lead):** import ignition into the workspace, verify Linux boot and
   snapshot on the M1 with the screen locked, set up the feed and tooling.
2. **Lanes in parallel:** VMM (flintvm-vmm), guest (agent + images), daemon + CLI (DX), docs.
3. **Integration:** `flintvm run alpine -- echo hi` end to end; fork; snapshot; pools.
4. **Hardening and release:** tests, soak, locked-screen gates, install script,
   Homebrew formula, v0.3.10.
5. **Stretch:** hatchway driver (in hatchway's own repo).
