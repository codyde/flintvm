# flintvm CLI and daemon

Install: `curl -fsSL https://flintvm.buildwithcode.io/install.sh | sh` · Website: <https://flintvm.buildwithcode.io/>

`flintvm` is the human interface; `flintvmd` is the daemon that owns VMs. The CLI
auto-starts `flintvmd` on first use, so `flintvm run` works with no setup beyond a
kernel and rootfs.

It only starts (and only clears a stale socket for) the daemon of the store
it owns: `<data dir>/flintvmd.sock`, where the data dir is `FLINTVM_DATA_DIR`
or `~/.flintvm`. Pointed at any other socket (`--socket`, `FLINTVM_SOCKET`),
for example another tool's flintvmd with its own data dir, it never starts a
daemon, never removes the socket file and never signals that daemon's
process by pid file. If nothing answers, it stops with
`error[daemon_unavailable]: no flintvmd is answering at SOCKET`. A socket
file is treated as stale only when connecting is refused (or it is
missing); a timeout or any other error leaves it alone. A daemon that
accepts connections but doesn't answer `/v1/info` within 10 s is reported
as not answering instead of hanging the CLI.

## Quick start

`flintvm` alone prints three starting commands. Use `flintvm --help` for the full
list. `doctor` treats an idle daemon and an empty image store as normal.
`workspace create` pulls missing images just like `run`. To prepare the
one-time agent build (~2–3 minutes, ~3 GB on disk), run `flintvm pull agent`.

```sh
flintvm doctor                       # check macOS, chip, signing, assets
flintvm run                          # boot the default image, open a shell
flintvm run alpine -- uname -a       # run a command, print output, exit with its code
flintvm run -d --name web            # boot in the background (detach)
flintvm ls                           # NAME FROM STATE IMAGE CPUS MEM PORTS AGE ID
flintvm logs web                     # guest console
flintvm stop web && flintvm rm web

flintvm network create app           # named network: peer DNS + direct TCP/UDP
flintvm run -d --name db --network app --alias database postgres
flintvm run --network app -- psql -h database   # resolves db/database from any member
```

`flintvm run --timings` prints where a create spent its time (image resolve, disk
clone, DB insert, VMM spawn, VM running event, agent ready, finalize) and the exec
time. A non-`--keep` run removes the VM in the daemon after the exec stream ends,
so the exit code comes back before VMM shutdown.

`flintvm run IMAGE` with no command stays foreground: it runs the image's default
command (Entrypoint + Cmd) attached — `alpine` drops you into `/bin/sh`,
`python:3.12-slim` into a Python REPL — or a shell when the image defines no
command. VMs are removed when the command exits unless `--keep` is passed. A
failed exec or shell keeps the VM so its console can be inspected.

`flintvm run -d IMAGE` is the service path, like `docker run -d`: the agent (PID 1)
starts the image's OCI `Entrypoint` + `Cmd` as the VM's supervised main service.
It honours `Entrypoint`, `Cmd`, `Env`, `WorkingDir`, `User` (name or `uid:gid`
via the image's `/etc/passwd` and `/etc/group`) and `StopSignal`, and sends the
service's stdout/stderr to the guest console (`flintvm logs NAME`). `ExposedPorts`
is informational: if an exposed port is not mapped with `-p/--publish`, `run -d`
prints a hint. `flintvm inspect NAME` reports `service  running` or
`service  exited(CODE)` (JSON `service.state`, `exit_code`, `restarts`).
`flintvm stop` sends `StopSignal` (default `SIGTERM`) to the service process group
before powering off.

```sh
flintvm run -d --name pg -e POSTGRES_PASSWORD=flintvm postgres:17-alpine
flintvm exec pg -- psql -U postgres -tAc 'select version()'
flintvm logs pg --tail 20
flintvm inspect pg                     # service  running
flintvm stop pg                        # StopSignal -> sync -> poweroff
```

Overrides follow Docker semantics:
- Trailing args replace the image `CMD` and keep `ENTRYPOINT`:
  `flintvm run -d postgres:17-alpine -- postgres -c fsync=off`.
- `--entrypoint CMD` replaces `ENTRYPOINT` (pass `--entrypoint ""` to clear it).
- `--restart no|on-failure|always` sets the service restart policy (default `no`;
  restarts back off from 100 ms to 1 s).
- `--no-cmd` disables the main service and boots an exec-driven VM.

Which images get a service: if the effective command is a single interactive
shell (`/bin/sh`, `/bin/bash`, `sh`, `bash`, `ash`, `dash`, `zsh`, `fish`) —
`alpine`, `ubuntu`, the built-in `agent` image — `-d` treats it as "no service"
and boots idle for `flintvm exec`/`flintvm shell`, like before. Explicit
`--entrypoint` or trailing args always run. `flintvm build` build VMs and workspace
VMs never start a service.

Snapshots and forks include the supervised service: snapshot a running Postgres
VM and `flintvm fork` yields clones whose Postgres is already running and still
supervised. Images built by an older flintvm carry an older guest agent; `run -d`
then fails with a hint to rebuild: `flintvm pull IMAGE --refresh`.

## Building images: `flintvm build`

`flintvm build -f Flintfile -t NAME` runs a tiny recipe in a throwaway microVM
booted from the `FROM` image (with `--net user`), then registers the VM's disk
as a flintvm image with its entrypoint/cmd/env/workdir/user metadata. The image is
usable anywhere a pulled image is (`flintvm run NAME`, `flintvm workspace create
--image NAME`).

```text
FROM <oci ref or flintvm image>     # e.g. ubuntu:24.04, alpine:3.21, agent
DISK 12G                          # optional flintvm extension; default 8G
RUN <shell command>               # runs in the build VM as root (or current USER)
COPY <host path> <guest path>     # relative host paths resolve against the Flintfile dir
ENV <KEY>=<VALUE> ...             # repeatable; multiple pairs per line allowed
WORKDIR <path>                    # relative to the previous WORKDIR; created in the image
USER <name|uid[:group|gid]>       # default exec user and user for later RUN steps
ENTRYPOINT ["arg", ...]           # JSON exec form or shell form
CMD ["arg", ...]                  # JSON exec form or shell form
```

Line continuations (`\`) and `#` comments work like Dockerfiles. `COPY` copies
files/directories (tar over the agent, root-owned, modes/symlinks preserved);
a source directory copies its contents into the guest path; a trailing `/` on a
file destination places the file inside that directory.

`FROM` OCI bases are pulled automatically if missing; the base image's sparse
ext4 is grown when needed (the shared base is rebuilt with the larger size; the
build VM gets its own clone). Build failure removes the build VM and leaves no
image. `RUN`/`COPY`/`ENV`/`WORKDIR`/`USER`/`CMD`/`ENTRYPOINT` are executed in
order; the final config is written to `/etc/flint/{env,cmd.json,workdir,user}`
inside the disk and stored on the registered image for daemon-side defaults.

Whole-build caching: the daemon hashes the recipe plus `COPY` source contents
into the `flint.recipe` label. Rebuilding the same recipe returns the existing
image (`cached`) unless `--no-cache` is passed. `flintvm build` streams each step
and its command output; `--json` prints the final response only.

### The built-in `agent` image

`images/agent/Flintfile` is bundled into the binaries. `flintvm run agent` and
`flintvm workspace create NAME --image agent` build it on first use with progress
and cache it under the name `agent`; daemon API callers that request image
`agent` also get a lazy first-use build. See `images/agent/README.md` for the
contents (Ubuntu 24.04 arm64, git/build tools, Python+uv, Node 22+pnpm, Go,
Docker CLI, Claude Code, Codex CLI, opencode, non-root `agent` user with
passwordless sudo, `/work` workdir) and measured size/build time. API keys are
never written into the image; they are runtime secrets.

## Commands

| Command | Notes |
|---|---|
| `run [IMAGE] [-- CMD]` | `-n/--name`, `--cpus`, `-m/--mem 1g`, `--disk 20g` (grow the VM's disk and its ext4 at boot; never below the image's size; needs an image whose agent has `grow-root`, else `flintvm pull IMAGE --refresh`), `-e K=V`, `-p/--publish [ADDR:]HOST:GUEST` (default binds 127.0.0.1; non-loopback prints a warning), `--net full\|none\|dev\|llm\|allow:<…>`, `--network NETWORK`, `--alias NAME` (repeatable), `--label`, `--idle SECS` (0/off disables, 30m/1h accepted; default off), `-t`, `-d`, `--keep`, `--entrypoint CMD`, `--no-cmd`, `--restart no\|on-failure\|always`. `-d` runs the image ENTRYPOINT+CMD as a supervised service (single-shell CMDs are treated as no service); override CMD with trailing args, ENTRYPOINT with `--entrypoint`, status via `inspect` and output via `logs` |
| `ls` / `ps` | `--running`, `--filter running\|paused\|stopped\|error` or `--filter label=k=v`, `--tree` (nest forks under their source VM), `--json` (array). `FROM` shows fork lineage (`snap:<snapshot>` / `ws:<workspace>`; JSON `lineage`). Idle-paused VMs show `paused (idle)` and JSON `paused_reason: "idle"`; `idle_secs` is the per-VM override |
| `exec NAME -- CMD` | streams stdin/stdout/stderr with low latency (stdin is not buffered to EOF), propagates the exit code, drains already-buffered output and returns when the main process exits (background children holding stdio do not block it), `-t` for a TTY, `-w` cwd, `-u` user, `-d/--detach` starts setsid-detached with stdio on the VM log and prints its PID |
| `shell NAME [-- SHELL]` | interactive PTY, resize forwarded (Ctrl-] detaches) |
| `connect NAME PORT` | raw stdio ↔ guest vsock port (like `nc`); stdin EOF half-closes the write side and replies still stream back; safe for sequential and concurrent connections; 5252 is flint-agent |
| `cp SRC DST` | `NAME:/path` on exactly one side; files **and directories** (tar over exec) |
| `port add VM [ADDR:]HOST:GUEST` / `port rm VM HOST` / `port ls VM` | live published-port changes on a running VM (also persisted for stopped VMs and applied on next start). `add` binds immediately (non-loopback prints a warning), `rm` closes the listener, `ls` lists mappings (`--json` array). Works on plain VMs, forks and workspaces |
| `stop` / `start` / `rm [-f]` | accept names, ids or unique prefixes. `rm` also prints `removed N snapshot(s): ...` for snapshots deleted with the VM; removing a running VM hints the exact command (e.g. `flintvm rm -f web-test`) |
| `pause` / `resume` | hidden; process freeze until the VMM grows pause ops |
| `snapshot NAME [--name S] [--label k=v] [--allow-secrets-in-snapshot] [--on-fork CMD] [--env K=V]` | snapshot a running VM with at most 4 vCPUs (5+ is refused with a hint). `run --cpus N` is clamped to the host's core count at create, so the guard is on the VM's actual vCPUs; inherits VM labels. Refuses if managed secrets cannot be confirmed cleared; the override snapshots anyway with a `snapshot.warning` event. `--on-fork`/`--env` are recorded as the snapshot's default post-restore hook and `/run/flint/env` overrides for its forks |
| `snapshots ls [--vm NAME] [--label k=v]` / `inspect KEY` / `rm KEY [--force]` / `prune [--dry-run]` | `KEY` is a name, id or `VM/NAME`; deleting a snapshot with forks needs `--force`; a missing `rm` name hints that snapshots go with their VM (`flintvm rm VM`); prune removes orphaned records/dirs |
| `workspace create NAME [--repo PATH\|URL] [--image agent\|IMAGE] [--cpus N] [-m SIZE] [--disk SIZE] [-p [ADDR:]HOST:GUEST] [--mount HOST:GUEST[:ro]] [--net full\|none\|dev\|llm\|allow:…] [--network NETWORK] [--alias NAME] [-e K=V] [--secret NAME=@file\|env:VAR\|value] [--idle SECS]` | persistent agent workspace: named VM, own disk, `/work` repo, warm stop/resume, secrets stored 0600 outside the VM disk, forwards tied to the workspace (`-p` binds 127.0.0.1 by default; non-loopback warns) |
| `workspace ls [--size]` / `inspect NAME` / `rm NAME [--force]` | list workspaces (`--json` array; `--size` adds allocated disk), inspect (secret names only), remove (refuses if forks reference it unless `--force`) |
| `workspace exec NAME -- CMD` / `workspace shell NAME` | starts/resumes the workspace first; also works on forks |
| `workspace stop NAME [--cold] [--allow-secrets-in-snapshot]` / `workspace start NAME` | default warm stop snapshots memory+disk (~20 ms resume, processes intact); `--cold` keeps only the disk; refuses if managed secrets cannot be confirmed cleared unless overridden |
| `workspace fork NAME [-n N] [--name-prefix P] [--keep-secrets] [--allow-shared-writes] [--allow-secrets-in-snapshot] [--idle SECS] [--publish [ADDR:]HOST:GUEST] [--no-start] [--network NET] [--alias NAME] [--on-fork CMD] [--env K=V]` | parallel clones from the workspace's current state; secrets are scrubbed and confirmed cleared before the internal snapshot (fail-closed unless `--allow-secrets-in-snapshot`); clones get secrets cleared by default; writable host mounts are refused unless `--allow-shared-writes` (read-only shares fork freely); `--idle` overrides the inherited timeout; `-p/--publish` repeats per clone, or uses `HOST+:GUEST` to increment per clone (`8081+:3000` → clone i host `8081+i`), fails up front if any host port is taken and prints the PORTS mapping per clone; network inherited from the workspace unless `--network` is given (`--alias` single-clone only); `--on-fork`/`--env` override the hook/env for these clones |
| `workspace diff NAME` / `workspace pull NAME [--branch B]` | clone mode: git diff in the guest vs the base commit; pull commits the guest tree into a host branch (never touches the host working tree). With a `--mount …:/work` live workspace, `pull` reports that the host directory is already the source of truth |
| `workspace secrets set NAME K=V…` / `unset NAME K…` / `ls NAME` | live-update secrets (persisted 0600, pushed to the running agent); listings show names only |
| `workspace gc` | delete orphan `ws-fork-*` snapshots and stale secret dirs, report allocated disk per workspace |
| `mcp` | stdio MCP server exposing [VM and workspace tools](#mcp-server) |
| `fork SOURCE [-n N] [--name X] [--name-prefix P] [--label k=v] [--cpus N] [-m SIZE] [--idle SECS] [-p/--publish [ADDR:]HOST:GUEST] [--no-start] [--timings] [--network NET] [--alias NAME] [--on-fork CMD] [--env K=V]` | restores in parallel; each clone gets a distinct MAC, a confirmed clock/RNG reseed (or VMGenID-only with a warning for old images; `FLINTVM_STRICT_RESEED=1` fails closed), and the optional post-restore hook (`FLINTVM_FORK_INDEX`, `FLINTVM_VM_NAME`, `FLINTVM_PARENT`) plus `/run/flint/env` overrides, and (if the source was on a named network) its own network name/overlay IP; `--network` overrides the network, `--alias` is single-clone only; cpus/memory (and `--disk`) must match the snapshot: clones keep its disk size; `--idle` overrides the snapshot's idle timeout (0 disables; omitted inherits); `--publish` repeats per clone or `HOST+:GUEST` increments per clone (`8081+:3000` → clone i host `8081+i`), validates all host ports up front and prints the PORTS mapping per clone; `--timings` prints per-clone copy/insert/spawn/ready/finalize |
| `images import NAME DISK [--label k=v]` / `images rm NAME` | register a prebuilt arm64 ext4 (magic + size validated) as a runnable image |
| `logs NAME [-f] [--tail N] [--vmm]` | guest console; `-f` follows until the VM stops, resumes a paused VM and keeps it awake while followed; `--vmm` shows VMM events/diagnostics |
| `build -f Flintfile -t NAME` | build an image from a Flintfile in a throwaway VM (see below); `--no-cache`, `--cpus`, `-m`, `--disk`, `--label` |
| `pull IMAGE [--refresh]` / `images` | OCI → ext4 with progress bars; `--refresh` deletes the cached build first (e.g. to pick up a newer guest agent); images are shared read-only bases, cloned per VM. `flintvm pull agent` builds/returns the bundled agent image |
| `inspect NAME` | full details including `service running` / `service exited(CODE)`, `cmd`, `--json` (includes `rng_reseed: "confirmed"\|"vmgenid-only"` for restored/forked VMs) |
| `info` | versions, host, backend, budget, capabilities, `--json` |
| `events` | SSE stream of state changes, one line per event, `--json`; includes `net.denied` for blocked egress |
| `net log NAME [--since N] [--limit N]` | recent egress decisions (action, protocol, destination, domain, reason, bytes) |
| `net policy NAME [SPEC]` | print the live policy, or replace it (`full`, `none`, `dev`, `llm`, `allow:<…>`, JSON) |
| `network create NAME` / `network ls` / `network rm NAME` | named userspace networks: private `10.89.N.0/24` overlay, DNS by VM name/alias, direct VMM-to-VMM TCP/UDP. `rm` refuses while VMs or snapshots reference it. Same-network peers are allowed even under `--net none --network NAME`/allowlists; other traffic and other networks stay isolated. See `docs/NETWORKING.md` |
| `daemon status\|start\|stop\|restart\|install\|uninstall` | `install` writes `~/Library/LaunchAgents/com.flint.flintvmd.plist` |
| `daemon config [ls\|get KEY\|set KEY VALUE]` | `vm_budget`, `kernel`, `rootfs`, `image`, `vmm_bin`, `idle_pause` (e.g. `30m`, `off`), `strict_reseed` (true rejects old agents that cannot confirm RNG reseed) |
| `plugin install NAME\|URL [--publisher-key KEY] [--set K=V] [--plan] [--accept-plan-digest D]` | NAME is looked up in the flintvm index (`https://flint.hatchway.run/plugins/index.toml`, key built in; `FLINTVM_PLUGIN_INDEX`/`FLINTVM_PLUGIN_INDEX_KEY` override it); verify a publisher plugin's minisign-signed manifest and pinned programs, show the plan (files, LaunchAgents, argv/env, network destinations, VM limits, Keychain items, what it can never do), ask, then install: stage the release, run its login once (browser approval), store secrets in the login Keychain, write `~/Library/LaunchAgents/org.flintvm.plugin.NAME.SERVICE.plist` and start the services until they report ready. Interrupted installs resume; installed ones are verified/repaired. `--plan` changes nothing; `--accept-plan-digest` installs without a prompt if the consent digest (signed manifest bytes + key + `--set` values) matches. See [plugins.md](plugins.md) |
| `plugin search [QUERY]` | the plugins in the flintvm index (fetched and verified; names containing QUERY), `--json` |
| `plugin ls` / `status NAME` / `logs NAME [--service ID] [--tail N] [-f]` | installed plugins (`--json`); jobs, health, identity, Keychain items (names only) and next step; redacted service logs |
| `plugin auth NAME [login\|status\|logout]` / `upgrade NAME [--set K=V] [--plan] [--accept-plan-digest D]` / `rm NAME [--purge [--yes]]` / `reconcile` | log in again or log out (revoke + forget keys); upgrade to the publisher's newer release (asks only for new grants; any failure restores the old release by itself, without asking); remove everything except declared retained data (`--purge` too), keeping a pending remote revoke if the hub is unreachable; make LaunchAgents match installed plugins and retry pending revokes (runs at login, and every 15 minutes while one is pending) |
| `plugin adopt NAME VM...` | explicitly move your VMs (and their snapshots) into a plugin's flintvmd namespace; refuses workspace VMs and VMs another plugin owns. VMs a plugin creates show as `plugin.<tag>.<name>`; the `flint.owner` label and `plugin.` names are reserved for this |
| `plugin adopt NAME --from-data-dir DIR [--from-image-store DIR] VM...` | import stopped VMs from another flint 0.1/flintvm data directory (e.g. a `hatchway hosts connect` host's private store, its daemon stopped) into flintvmd, owned by the plugin: disks, snapshots, image bases and kernels, paths rewritten, atomic per VM; the source rows are marked `flint.moved_to` and its files kept. See [plugins.md](plugins.md#migrating-boxes-from-another-store) |
| `plugin set NAME KEY=VALUE... [--plan] [--accept-plan-digest D]` / `plugin config NAME` | change an installed plugin's settings without the network: values are checked against the publisher's bounds, the plan is rendered again, grants they add (e.g. more VMs) are listed and need consent or the digest from `--plan`, then the config files and jobs are rewritten and only the services affected restart; a failure restores the previous values. `config` shows each setting's value, whether it was set or is the default, and what it accepts (also in `status`). `upgrade NAME --set K=V` does the same with a newer release |
| `plugin restart NAME [--service ID]` / `plugin restart --stale` | start a plugin's jobs again in order (clears a crash loop) and wait until each is ready; `--stale`: only plugins whose services still run a different flintvm than this one or flintvmd (after an upgrade). `daemon start`/`restart` and `install.sh` do this by themselves |
| `plugin sign MANIFEST [--publisher ID] [--key-file KEY]` | publishers: sign a manifest. The first run for a publisher ID creates its Ed25519 key in the login Keychain (`org.flintvm.plugin-signing`); writes the public key into `[publisher]`, signs, verifies, writes `MANIFEST.minisig`. `--print-public-key` prints the public key; `--export-secret-key FILE` writes the secret (0600, for an offline backup). `FLINTVM_SIGNING_KEY` (CI) or `--key-file` replace the Keychain |
| `plugin index add NAME URL [--index FILE] [--days N]` / `index show [FILE]` / `index key` | index owner: verify the manifest at URL and add or update NAME (min_release from it), bump the version and expiry, sign with the index key (Keychain account `index`, created on first use); show an index and check its signature (no FILE: the live flintvm index); print the index public key (`--export-secret-key FILE` to back it up) |
| `plugin rm NAME --abandon-revoke` | after an offline removal, give up on the pending remote revoke (deletes the identity kept for it); `plugin rm NAME` alone retries it now |
| `doctor` | ✓/✗ for each prerequisite with a fix line; `--json` |
| `licenses` | bundled/linked third-party components with licenses and corresponding-source links; `--json` |
| `completions bash\|zsh\|fish\|elvish\|powershell` | |

Every read command supports `--json`. Global flags: `--socket PATH`, `--no-color`,
`-q/--quiet`.

Errors that have a stable code print as `error[CODE]: message` plus a `hint:`
line and exit 1 (today: `flintvm plugin …`, e.g. `error[signature_invalid]`).
With `--json` such errors are one JSON object on stderr,
`{"error": "...", "code": "...", "hint": "..."}`, and stdout stays empty.

`--net none` without `--network` boots the VM with **no network device at all**
(only loopback; no `eth0`) — a stronger boundary than a policy-blocked NIC.
`--net none --network NAME` instead keeps the userspace NIC with policy `none`
so same-network peers resolve/connect while all other egress is blocked; live
`flintvm net policy NAME none` / JSON policy `none` blocks egress on an existing
userspace NIC. `--alias` requires `--network`.

## Long-running processes inside a VM

`flintvm exec` follows `docker exec`: it returns as soon as the main process
exits and closes its streams, even if a background child inherited stdout or
stderr. For a service that should outlive the CLI connection, start it
detached so it gets its own session and its output goes to the VM console log
(`flintvm logs NAME`):

```sh
PID=$(flintvm exec -d web -- /usr/local/bin/myapp --config /etc/myapp.toml)
flintvm logs web --tail 50
flintvm exec web -- kill "$PID"
```

`flintvm exec -d` runs `setsid`, redirects stdin to `/dev/null` and
stdout/stderr to the VM's console/log (`/dev/console`, `/dev/null` fallback),
prints the PID, and does not wait for the process. A `nohup myapp &` inside a
normal `flintvm exec` also returns once the shell exits, but `-d` gives you a
stable PID and avoids the background job dying with the session.

Restored snapshots/forks resume old processes with their old connections;
use `--on-fork`/`--env` to restart or reconfigure them (see
[workspaces.md](workspaces.md) and [snapshots-and-forks.md](snapshots-and-forks.md)).

## Files

```
~/.flintvm/
  flintvmd.sock          API socket (0600)
  flintvmd.pid           daemon pid
  state.db             SQLite: vms, snapshots, images
  config.json          optional: vm_budget_mib, kernel, rootfs, image, vmm_bin
  logs/flintvmd.log      daemon log
  kernels/flint-kernel-6.18.67-arm64   pinned guest kernel (auto-fetched)
  assets/             optional legacy/dev flint-agent and vmlinux
  images/              OCI image store: blobs, rootfs.ext4 bases, meta.json
  plugins/<name>/       plugin installs: receipt.json, journal.json, releases/, config/, state/, logs/, health/, r/
  vms/<id>/
    disk.img           APFS clone of the image base (writable copy)
    console.log        guest console
    vmm.log            VMM diagnostics + machine-readable events
    net.json           named-network membership + peer directory (written at start)
    snapshots/<name>/  vmstate, memory, gic, disk, manifest

/tmp/flint-<uid>/<id>/ # short socket paths (AF_UNIX limit is 104 bytes)
    vsock.sock          Firecracker-style vsock UDS (+ vsock.sock_5253)
    control.sock        line-JSON VMM control (also receives net_directory pushes)
    peer.sock           named-network peer TCP listener (per network member)
    udp.sock            named-network peer UDP datagram socket
```

## Environment

Each variable is also read under its flint 0.1 name (`FLINT_DATA_DIR` for
`FLINTVM_DATA_DIR`, and so on) until 0.4.0; using only the old name prints a
one-time note on stderr.

| Variable | Effect |
|---|---|
| `FLINTVM_DATA_DIR` | replace `~/.flintvm` |
| `FLINTVM_RUN_DIR` | per-VM socket directory (default `/tmp/flint-<uid>`) |
| `FLINTVM_SOCKET` | API socket path |
| `FLINTVM_KERNEL` | guest kernel override (default: pinned flintvm kernel, cached under ~/.flintvm/kernels) |
| `FLINTVM_AGENT` | flint-agent binary injected into images |
| `FLINTVM_ASSETS` | asset directory (default lookup: `<exe>/../share/flintvm`, then `~/.flintvm/assets`) |
| `FLINTVM_IMAGE_STORE` | OCI image store (default ~/.flintvm/images) |
| `FLINTVM_NET` | default network mode (user, none, socket_vmnet) |
| `FLINTVM_NET_SOCKET` | socket_vmnet daemon socket (only for --net socket_vmnet) |
| `FLINTVM_ROOTFS` | local rootfs for the fake/dev backend |
| `FLINTVM_IMAGE` | default image name |
| `FLINTVM_VMM` | `flintvm-vmm` path |
| `FLINTD` | `flintvmd` path for auto-start |
| `FLINTVM_VM_BUDGET_MIB` | total VM memory budget (default 60% of RAM) |
| `FLINTVM_FAKE_VMM=1` | in-process fake backend (tests, non-Apple hosts) |
| `FLINTVM_INIT` | guest init (default `/sbin/flint-init`) |
| `FLINTVM_SHELL` | shell used by `run`/`shell` (default `/bin/sh`) |
| `FLINTVM_BOOT_TIMEOUT_MS` | readiness timeout (default 15000) |
| `FLINTVM_STRICT_RESEED` | `1`/`true` requires the guest agent to confirm `RNDADDENTROPY` + `RNDRESEEDCRNG` on restore/fork; old agents fail closed instead of falling back to VMGenID-only with a warning |
| `FLINTVM_PLUGIN_INDEX` / `FLINTVM_PLUGIN_INDEX_KEY` | plugin short-name index (HTTPS URL or local file, with `.minisig` beside it) and the minisign key that signs it; no index ships yet. New in the plugin work: no `FLINT_*` alias |
| `FLINTVM_SIGNING_KEY` | base64 secret signing key (the second line of an exported minisign key) used by `plugin sign` / `index add` instead of the Keychain, for CI and Linux; announced in one line. Keep it in your CI secret store |
| `FLINTVM_PLUGIN_CA_FILE` | PEM CA certificates that **replace** the public TLS roots for plugin downloads (publisher testing against a local server); shown as a note on every use |
| `FLINTVM_PLUGIN_RESOLVE` | `host:port=ip:port[,…]`: connect plugin downloads for `host:port` to `ip:port` (TLS still checks `host`); publisher testing; shown as a note on every use |
| `FLINTVM_IDLE_PAUSE_SECS` | daemon-wide default for auto-pausing any idle VM (plain `run` VMs, forks, workspaces) after this many seconds (default off/0; 1800 = 30 min). Per-VM `--idle` overrides; `--idle 0` disables even when this is set. Plain VMs stay off by default because `run -d` services look idle while waiting for requests |

## API (v1, HTTP/1.1 + JSON over the unix socket)

```
GET  /v1/info                      host, versions, capabilities, budget
GET  /v1/vms                       {"vms": [...]}; `?label=k=v` filters (repeatable)
GET/POST /v1/networks              list {"networks":[...]} / create {"name": "..."} (subnet 10.89.N.0/24)
GET/DELETE /v1/networks/{name}     inspect (members in vms[]) / remove (409 while VMs or snapshots use it)
POST /v1/vms                       create (and boot unless start=false); optional idle_secs, network, aliases[], entrypoint, no_cmd, restart ("no"|"on-failure"|"always"); response includes service_spec/service status
GET/DELETE /v1/vms/{key}           ?force=1 to remove a running VM
POST /v1/vms/{key}/start|stop|pause|resume
POST /v1/vms/{key}/exec            streams NDJSON: {"stream":"stdout","data":b64}, {"exit":N}; body may set env/cwd/user/stdin/image_exec/detach; detach:true returns {"pid":N}
POST /v1/vms/{key}/connect?port=N  HTTP upgrade to a raw bidirectional guest vsock stream
GET  /v1/vms/{key}/ports           {"ports": [PortMapping, ...]}
POST /v1/vms/{key}/ports           add/publish a port {"host": N, "guest": N, "bind"?: "ADDR"} → VmInfo
DELETE /v1/vms/{key}/ports/{host}  remove a published port → VmInfo
GET  /v1/vms/{key}/shell           HTTP upgrade to a raw bidirectional stream
GET  /v1/vms/{key}/logs            ?follow=1&tail=N
GET/PUT /v1/vms/{key}/files?path=  guest agent file access
POST /v1/vms/{key}/snapshots       {"name": "...", "labels": {...}, "allow_secrets_in_snapshot": false, "on_fork"?: "CMD", "env"?: {"K":"V"}}
POST /v1/vms/{key}/fork            {"count": N, "name": "...", "name_prefix": "...", "labels": {...}, "cpus": N, "mem_mib": N, "idle_secs"?: N, "ports"?: [{host, guest, bind?, stride?}], "start": true, "network"?: "NET", "aliases"?: ["ALIAS"], "on_fork"?: "CMD", "env"?: {"K":"V"}}
                                   ports default empty; stride: 1 expands HOST+:GUEST per clone; all bindable/unique ports validated before any clone is created
                                   → {"vms": [...], "timings": [{name, total_ms, chain_copy_ms, db_insert_ms, spawn_ms, vmm_running_ms, agent_sync_ms, finalize_ms}]}
GET  /v1/snapshots?vm=NAME&label=k=v   list
POST /v1/snapshots/prune           {"dry_run": false} → {"pruned": ["vm/name", ...]}
DELETE /v1/snapshots/{key}?force=1 remove (refuses if live forks use it)
GET/POST /v1/workspaces           list (?size=1 adds disk_bytes) {"workspaces":[...]} / create {name, image?, repo?, cpus?, mem_mib?, mounts?, ports?, net?, network?, aliases?, env?, secrets?, host_repo?, idle_secs?}
POST /v1/workspaces/gc            {freed_bytes, pruned, workspaces:[{name,disk_bytes,snapshots}]}
GET/DELETE /v1/workspaces/{name}  inspect / remove (?force=1 survives forks)
GET/POST /v1/workspaces/{name}/secrets   names only / {set:{...}, unset:[names]} → names
POST /v1/workspaces/{name}/start  start or resume (warm restore or cold boot)
POST /v1/workspaces/{name}/stop   {"cold": false, "allow_secrets_in_snapshot": false} → warm snapshot+stop; {"cold": true} keeps disk only
POST /v1/workspaces/{name}/fork   {"count", "name_prefix", "clone_name"/"name", "keep_secrets", "allow_shared_writes", "allow_secrets_in_snapshot", "idle_secs"?, "ports"?, "start", "network"?, "aliases"?, "on_fork"?, "env"?} → {"vms": [...]}
POST /v1/workspaces/{name}/diff   {"diff": "...", "base_commit": "..."}
POST /v1/workspaces/{name}/pull   {"branch"?} → {"branch", "commit", "host_repo"}
GET  /v1/images                    POST /v1/images/pull[?stream=1] (NDJSON progress; "agent" builds the bundled image)
POST /v1/images/import             {"name": "...", "path": "/host/disk.ext4", "labels": {...}, "config"?: {...}}
POST /v1/images/build[?stream=1]   {"tag": "...", "recipe": "<Flintfile text>", "context_dir"?: "/abs/dir", "labels"?, "no_cache"?, "cpus"?, "mem_mib"?, "disk_size_bytes"?}
                                   → BuildImageResponse {image, cached, build_ms, steps, recipe_hash}; stream=1 sends BuildProgress frames (phase step/stream/data) then the response
GET  /v1/events                    SSE
POST /v1/shutdown                  graceful daemon exit
```

Errors are `{"error": "...", "code": "...", "hint": "..."}` with a 4xx/5xx status.
The CLI prints the error and hint as two lines and exits non-zero. Request
bodies are strict: unknown top-level fields (request structs) and unknown
fields inside shared nested request objects (`ports`, `volumes`, `mounts`,
`config`) return HTTP 400 (`code: bad_request`) naming the offending field.
Shared response types (`PortMapping`, `Volume`, `WorkspaceMount`,
`ImageConfigInfo`) stay lenient when clients deserialize responses, so a newer
daemon can add fields without breaking older CLIs/MCP/third-party clients.
`VmInfo` / `ls --json` includes `lineage` (`snap:<snapshot>` or
`ws:<workspace>`) and `parent` (snapshot id) for forks, plus `ports[].bind`
when a non-default bind address is configured.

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
| `vm.ready` | guest+agent ready, adoption after restart, resume (`message: "resumed (idle)"` for an idle wake) |
| `vm.stopped` | stopped by user or reconciled after a daemon restart |
| `vm.exited` | the VM process exited on its own (`state: stopped`, message has the code) |
| `vm.removed` | record and files deleted |
| `vm.forked` | a clone was created from a snapshot (`snapshot` names it) |
| `vm.error` | boot/forward failure (see `last_error`) |
| `vm.state` | pause transitions; idle auto-pause has `state: "paused"` and `message: "paused (idle)"` |
| `workspace.created` | a workspace finished creating and booted (`labels.flint.workspace`) |
| `workspace.started` | a stopped workspace cold-booted or warm-restored (`message` says which) |
| `workspace.stopped` | a workspace stopped, warm snapshot or `--cold` (`message`) |
| `workspace.paused` / `workspace.resumed` | idle auto-pause (`message` mentions idle) or explicit pause/resume; resume is also emitted on transparent wake |
| `workspace.forked` | `workspace fork` created clones (`snapshot` names the source checkpoint) |
| `workspace.removed` | workspace metadata and secrets deleted |
| `snapshot.created` / `snapshot.removed` | snapshot lifecycle (`snapshot` field) |
| `snapshot.warning` | `--allow-secrets-in-snapshot` proceeded although agent secrets could not be confirmed cleared |
| `daemon` | daemon notes |

`labels` mirrors the VM's labels; `vm_id`/`vm_name` are stable so supervisors can
join on them. List commands print a plain array under `--json`.

## Workspaces

A workspace is a persistent named VM with its own disk, a repo under `/work`,
warm stop/resume and managed secrets. See [workspaces.md](workspaces.md) for the
end-to-end agent workflow with real output. It survives `flintvmd` restarts (the VM is
adopted if running; stopped workspaces keep their snapshot on disk) and host
restarts (the workspace row, disk and state snapshot are on disk).

```sh
flintvm workspace create demo --image agent --repo ./my-repo \
    --secret ANTHROPIC_API_KEY=env:ANTHROPIC_API_KEY --env CI=1
flintvm workspace exec demo -- sh -c 'cd /work && make test'
flintvm workspace stop demo                 # snapshot memory+disk; resume is ~20 ms
flintvm workspace start demo                # processes, cwd, env, files intact
flintvm workspace fork demo --clone-name trial
flintvm workspace exec trial -- sh -c 'cd /work && echo hello > flint-example.txt'
flintvm workspace diff trial
flintvm workspace pull trial --branch result-1
flintvm rm -f trial
flintvm workspace rm demo
```

- **Images:** `--image agent` names the agent image (built by the images lane);
  use an image with `git`, `tar`, `mktemp` and writable `/work` for clone mode.
- **Repo modes:** a local path is copied into `/work` as a tar of tracked +
  untracked-not-ignored files plus `.git` (uncommitted changes included); a URL
  is cloned inside the guest. The base commit is recorded at creation.
  `workspace pull` commits the guest tree if dirty, bundles `HEAD` from the
  guest and fetches it into the host repo as a new branch (default
  `flint/<name>`). Only refs are written — the host working tree is never
  touched. For a URL workspace, `pull` targets the host git repo you ran the
  command from (or API `host_repo`); otherwise it errors with a hint.
- **Secrets:** `--secret NAME=@file|env:VAR|value` values are resolved by the
  CLI and stored by flintvmd in `<data-dir>/workspaces/<name>/secrets.json` with
  mode `0600` (directory `0700`), never in labels, the state DB, the VM disk or
  the API listing (inspect shows names only). At boot/resume the agent receives
  them over vsock (additive `secrets` op / `sync` field), exports them as
  default env for every exec and mirrors them as `0600` files under
  `/run/secrets` (tmpfs). Before any snapshot (including `workspace fork` and
  warm stop) flintvmd clears the agent map and `/run/secrets`, then confirms via
  the additive `secrets_status` op that both are empty; if the clear or
  confirmation fails the snapshot is refused unless
  `--allow-secrets-in-snapshot` is passed (which emits `snapshot.warning`). On
  success the map is re-injected into the live workspace; forks get an explicit
  `clear` (default) or, with `--keep-secrets`, the stored secrets. Scrubbing
  exactly removes the agent's managed references, not copies already held by
  running processes (env/argv/heap/children), files elsewhere, or freed bytes
  in guest RAM; snapshots are plaintext at rest, so protect the data dir.
- **Forks:** `workspace fork` snapshots the workspace's current state (secrets
  scrubbed) and restores N clones in parallel; clones are regular VMs with
  `flint.workspace_src` / `flint.secrets` labels, so `workspace diff/exec/pull`
  accept fork names. Workspace forks with `keep` labels are also treated as
  secret-bearing for scrub checks even if the source secret file changed. Workspaces support at most 4 vCPUs (the snapshot, fork and warm-stop limit).
- **Ports:** `-p [ADDR:]HOST:GUEST` forwards are owned by the workspace VM:
  they are bound on create/start (127.0.0.1 by default; a non-loopback address
  prints a one-line warning), closed on stop and re-bound on resume. A
  connection to a paused workspace's forward resumes it before the guest is
  contacted (the same activity hook also keeps idle detection honest).
  `workspace fork -p/--publish` publishes per clone (use `HOST+:GUEST` for
  non-conflicting ports, e.g. `8081+:3000`); without `--publish` clones start
  without forwards so siblings never contend for a host port. `flintvm port
  add/rm/ls` changes published ports live on running VMs (plain, fork or
  workspace).
- **Live secrets:** `flintvm workspace secrets set NAME KEY=VALUE…` persists the
  new set 0600 and pushes it to a running agent immediately (a paused workspace
  is resumed for the update); `unset` clears names and `/run/secrets` files;
  `ls` prints names only. Values never appear in `ls`, `inspect` or events.
- **Snapshot GC:** each `workspace fork` leaves a `ws-fork-*` checkpoint so its
  clones can restart. Removing the last dependent clone deletes that checkpoint;
  `flintvm snapshots prune` and `flintvm workspace gc` also remove unreferenced
  `ws-fork-*` snapshots and stale secret dirs. Warm stop snapshots (`ws-state-*`)
  are managed by the workspace and survive until the next stop/removal.
- **Disk report:** `flintvm workspace ls --size` and `flintvm workspace gc` show
  allocated bytes (APFS `st_blocks`) for the VM dir, snapshots and stored
  secrets. Logical sizes are larger because RAM/disk snapshots are sparse files.
- **Idle handling (all VMs):** `--idle N` on `flintvm run`, `flintvm fork`,
  `flintvm workspace create` and `flintvm workspace fork` sets a per-VM timeout
  (`0`/`off` disables; `30s`/`30m`/`1h` accepted); forks inherit the snapshot's
  value unless `--idle` overrides it. `FLINTVM_IDLE_PAUSE_SECS` /
  `flintvm daemon config set idle_pause 30m` is the daemon-wide default for VMs
  with no per-VM setting. **The default is off (0):** plain `run -d` services
  (web servers, databases) look idle while waiting for requests, so auto-pause
  is opt-in per VM or globally; `--idle 0` opts a VM out even when a global
  default is set. A VM is idle only when it has no in-flight guest operation
  (exec/shell/connect/cp/files/workspace ops), no followed console (`logs -f`,
  shell/PTY), no active port-forward client connection, no guest CPU
  above 5% of one core (sampled from the VMM process), and no guest network
  bytes/open connections in the last tick. Idle pause is a VMM vCPU park
  (control `pause`, no snapshot and no state loss; <1 ms), safe for forks
  sharing copy-on-write snapshot memory and for agent-held secrets (memory is
  untouched, so the fail-closed scrub rules for snapshots/warm stops do not
  apply). The next `exec`, `shell`, `logs -f`, `connect`, file op,
  workspace op, MCP call, API guest request, or inbound port-forward connection
  resumes it transparently and emits `vm.ready` (`resumed (idle)`).
- **Live mounts (`--mount HOST:GUEST[:ro]`):** wired to virtio-fs and persisted
  with the workspace (`VmInfo.volumes`, `flint.mounts=`); mounts are present at
  create, cold start and warm restore (the VMM requires matching shares on
  restore). Combining `--repo` with a mount covering `/work` is refused. Forking
  a workspace with a writable mount is refused unless `--allow-shared-writes`;
  read-only mounts fork freely. `workspace pull` on a live workspace says the
  host directory is the source of truth instead of creating a branch.
- **Network:** workspaces use the same policy grammar as `flintvm run` and it is
  enforced by the userspace gateway: `full`, `none`, `dev`, `llm`,
  `allow:<domains\|cidrs\|port:N>`, a JSON policy object or `@file`.
- **Images:** `--image agent` and `flintvm run agent` build the bundled
  `images/agent/Flintfile` on first use (~2–3 min, needs network) and cache it
  as `agent`; `flintvm pull agent` returns it. Any image with writable `/work`, `git`, `mktemp` and `tar`
  works for clone mode.

### MCP server

`flintvm mcp` runs a newline-delimited JSON-RPC 2.0 MCP server on stdio with
VM and workspace tools. Add it to Claude Code:

```sh
claude mcp add flintvm -- flintvm mcp
```

or to opencode (`opencode.json`):

```json
{
  "$schema": "https://opencode.ai/config.json",
  "mcp": {
    "flintvm": { "type": "local", "command": ["flintvm", "mcp"], "enabled": true }
  }
}
```

Clients that read an `mcpServers` file, such as Cursor and Claude Desktop, take
this block. Apps started from the Dock don't have your shell's `PATH`, so give
the full path:

```json
{
  "mcpServers": {
    "flintvm": { "command": "/Users/YOU/.flintvm/bin/flintvm", "args": ["mcp"] }
  }
}
```

Standard VM tools return JSON as both text and structured content. Use `name`
(a VM name or ID) to target one machine. Workspace VMs and their forks are
excluded. Only connect trusted agents: `vm_exec` can access guest environment
variables and files, including mounted shares.

- `vm_create` accepts optional `name`, `image`, `cpus`, `mem` (e.g. `2G`) or
  `mem_mib`, `env`, `ports` (e.g. `["8080:80"]`), `labels`, `net` and `start`.
  Missing images are pulled automatically. Set `start: false` to create stopped.
- `vm_list` optionally matches all supplied `labels`. `vm_inspect` returns one
  machine. Summaries exclude environment values and host paths.
- `vm_start`, `vm_pause`, `vm_resume`, `vm_stop` control power state.
- `vm_update` edits a stopped VM in place. For example,
  `{"name":"dev","cpus":1,"mem":"1G","labels":{"team":"api","old":null}}`
  merges labels and clears `old`. `flint.*` keys are reserved. Snapshot-backed
  VMs cannot be resized. Start the VM to use the new settings.
- `vm_exec` runs `command` via `sh -c` or an `argv` array on a running VM,
  with optional `cwd`. Check `exit_code`, `stdout`, `stderr` and `truncated`.
- `vm_rm` deletes a VM and its disk. Stop it first or explicitly set `force: true`.

Workspace tools: `workspace_create` (name, image, repo, cpus, mem, mounts, ports, net,
env, secrets, host_repo, idle_secs), `workspace_exec` (name, command or argv,
cwd), `workspace_read_file` (name, path), `workspace_write_file` (name, path,
content, mode), `workspace_fork` (name, count, name_prefix, clone_name,
keep_secrets, allow_shared_writes, allow_secrets_in_snapshot, idle_secs, ports, start), `workspace_diff` (name),
`workspace_pull` (name, branch),
`workspace_rm` (name, force). Secret values given as strings may use `@file` or
`env:VAR` and are resolved in the MCP server process.

## Testing

```sh
cargo test -p flint-api -p flint-client -p flintd -p flint
cargo test -p flint-net --test overlay      # two-guest DNS/TCP/UDP/isolation
tests/net-vm-e2e.sh                         # M1: named networks, postgres, forks, perf
tests/e2e-mac.sh                            # M1: full suite
```

All of it runs on any host with the fake backend; the process backend needs
macOS 15+ on Apple silicon and a signed `flintvm-vmm`.

## Known limits

- `POST /v1/vms` and `flintvm run` share one network default: the daemon config's
  `net` (`full,host:none` out of the box). Imported disks get the same virtio-net device as
  OCI images; an imported disk keeps its baked `/sbin/flint-agent`, so rebuild it
  with a current agent to pick up guest-side fixes.
- Guest port forwards (`-p`) are implemented in flintvmd with a vsock TCP forwarder
  (`127.0.0.1:HOST` → guest port), not the VMM's NAT port mappings; both work, the
  forwarder is what `flintvm run -p` uses. Forks start without forwards so restores
  never contend for a host port.
- Snapshots are full memory+disk images; dirty-tracked diff snapshots are not
  exposed yet.
- No TCP listener/bearer token yet (unix socket only).
- `cp` needs `tar` in the guest for directories (busybox tar is enough).
- Fork vCPUs/memory are fixed by the snapshot (mismatched overrides are refused).
