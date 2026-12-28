# Agent workspaces

A flintvm workspace is a persistent, named microVM with its own disk, a project
checkout under `/work`, warm stop/resume and managed secrets. It is the unit an
agent (or a person) uses to work on a repo in isolation: boot once, run the test
suite, fork several attempts, pull the best result back as a git branch.

Examples below are real output from an M1 Pro. Many use a small git-capable
Alpine image (`--image ws-git`) to keep the captures fast; the built-in
**`agent` image** works the same way (`--image agent`, or simply
`flintvm run agent`). It is built from the bundled Flintfile on first use
(~2m10s–2m44s, then cached) and contains Ubuntu 24.04 with git, Node 22,
Python 3.12 + uv, Go, Docker CLI and the Claude Code, Codex and opencode CLIs.
For clone mode, use an image with `git`, `mktemp`, `tar` and writable `/work`.
Run `flintvm pull agent` to prepare the built-in image ahead of time (~3 GB on
disk). For a first fork through branch pull, see [Getting started](getting-started.md#agent-workspaces-the-agent-image-and-host-mounts).

## Create a workspace from a repo

```sh
flintvm workspace create demo --image ws-git \
    --repo /tmp/guide-repo \
    --secret ANTHROPIC_API_KEY=s3cret --env CI=1
```

```
✓ demo  ws-git · 2 vCPU · 512 MiB · net full · repo /tmp/guide-repo · 1 secret
guest workdir /work · stop with `flintvm workspace stop demo` (warm resume)
```

`--repo PATH` copies the repo's tracked + untracked-not-ignored files and `.git`
into `/work` (uncommitted changes included). `--repo URL` clones inside the
guest instead. The base commit is recorded for `diff`/`pull`. A 506 MiB repo
(250 MiB file + 256 MiB `.git`) streams into the guest in ~3.7 s; the tar is
streamed in 64 KiB frames, not buffered in memory.

`--image`, `--cpus` (1–4), `--mem`, `--mount`, `--net`, `--env`,
`--secret` and `--idle` are available on create. `--net` uses the same policy
grammar as `flintvm run` (`full`, `none`, `dev`, `llm`, `allow:…`, JSON or
`@file`) and is enforced by the userspace gateway.

## Clone mode vs live edit mode

There are two ways to put a project in a workspace:

| | Clone mode (`--repo PATH\|URL`) | Live edit (`--mount HOST:/work`) |
|---|---|---|
| Where `/work` lives | copy inside the VM disk | the host directory, via virtio-fs |
| Host edits | not visible until `workspace pull` | visible immediately (and vice versa) |
| `workspace pull` | creates a branch in the host repo | reports that the host directory is the source of truth |
| Host files | the agent edits a copy, not your checkout | shared: the guest can modify the host directory |
| Best for | agents working on their own, parallel attempts | fast iteration on your own tree |

**Recommendation:** use clone mode for agents working on their own and for
parallel attempts. It protects your checkout from mistakes; it is not a security
boundary, so don't run untrusted code in either mode (see [SECURITY.md](SECURITY.md)). Use live edit mode when you want to edit on the Mac while the guest
runs tests, or when the repo is too large to copy.

```sh
# live edit: edit files on the Mac while the agent works in the VM
flintvm workspace create web --image agent --mount .:/work
# (the guest sees the same directory; changes on either side are immediate)

# clone mode: isolated copy, pull the result back as a branch
flintvm workspace create web --image agent --repo . 
flintvm workspace pull web --branch agent-result
```

A workspace can have several shares: `--mount ./repo:/work --mount ./cache:/cache:ro`.
Mount paths are canonicalized and persisted; they are present on create, cold
start and warm restore. Before every start/restore/cold boot the daemon checks
that each host path still exists and is a directory, returning a friendly error
naming the path instead of a VMM share failure. Combining `--repo` with a mount covering `/work` is
refused (pick one mode). Forks of a workspace with a writable mount are refused
by default because all clones would write the same host directory; pass
`--allow-shared-writes` to fork anyway, or use a read-only mount (`:ro`).

Real capture of live edit mode (Alpine image; identical with `--image agent`):

```
$ flintvm workspace create web --image alpine --mount /tmp/ws-live:/work
✓ web  docker.io/library/alpine:latest · 2 vCPU · 512 MiB · net full
$ flintvm workspace exec web -- sh -c "echo from-guest > /work/from-guest.txt"
$ cat /tmp/ws-live/from-guest.txt
from-guest
$ echo from-host > /tmp/ws-live/from-host.txt  # edit on the Mac
$ flintvm workspace exec web -- cat /work/from-host.txt
from-host
$ flintvm workspace stop web && flintvm workspace start web
✓ web  warm (snapshot ws-state-1797276336928)
✓ web  running · started in 40 ms
$ flintvm workspace exec web -- cat /work/from-guest.txt  # same share after warm restore
from-guest
$ flintvm workspace pull web
error: VM web's /work is a live host mount from /private/tmp/ws-live; there is nothing to pull — the host directory is the source of truth
$ flintvm workspace fork web --clone-name live-fork
error: snapshot web/ws-fork-… has writable host share (/private/tmp/ws-live -> /work); forked clones would write the same host directory
  hint: pass --allow-shared-writes to fork anyway, or snapshot with a read-only share
$ flintvm workspace fork web --clone-name live-fork --allow-shared-writes
NAME       STATE    BOOT
live-fork  running  56 ms
$ flintvm workspace exec live-fork -- cat /work/from-guest.txt
from-guest
```

Images built before virtio-fs support embed an older `flint-agent` that ignores
`flint.mounts`. The daemon now checks the agent's capability list in `ping`/
`ready`: with mounts configured, a VM whose agent lacks `virtiofs-mounts` fails
fast with:

```
the guest agent in image IMAGE does not support virtio-fs mounts
  hint: image built by an older flintvm; rebuild it: `flintvm pull IMAGE --refresh`
        (or re-import an updated disk)
```

OCI images built with the old schema auto-rebuild from cached layers on first
use (the image schema is now 3); `flintvm pull IMAGE --refresh` forces a rebuild,
and imported disks must be re-imported with a current agent.

## Run an agent (or a test suite) with the secret visible

```sh
flintvm workspace exec demo -- sh -c \
  'cd /work && test -n "$ANTHROPIC_API_KEY" && echo agent-key-visible && sh test.sh'
```

```
agent-key-visible
tests passed
```

Secrets are stored by flintvmd in a `0600` file outside the VM disk, delivered to
the agent over vsock, exported as default env for every exec and mirrored as
`0600` files in `/run/secrets` (tmpfs). A typical agent command is:

```sh
flintvm workspace exec demo -- claude -p "fix the failing test"
flintvm workspace exec demo -- sh -c 'cat /run/secrets/ANTHROPIC_API_KEY >/dev/null'
```

Secrets are agent-managed: flintvmd holds the values, the guest agent keeps them
in memory (as default env for future execs) and mirrors them as `/run/secrets`.
Before any snapshot, fork (which snapshots first) or warm stop, flintvmd asks the
agent to replace its managed set with the empty set and then confirms with the
agent's `secrets_status` op that the map and `/run/secrets` are both empty. If
the clear fails, the agent is unreachable, `secrets_status` is unsupported
(old image), or entries remain, the operation is **refused** with a
`secrets_not_cleared` error. The live VM is left running with its secrets.
Forks get them only with `--keep-secrets`.

What scrubbing does and does not remove:

- **Confirmed removed before the snapshot:** the agent's managed secret map
  (so execs after restore do not get them from flintvmd) and the files under
  `/run/secrets`. After the snapshot, the map is re-injected into the live
  workspace so it keeps working.
- **Still potentially in the snapshot:** anything a running process already
  read — its environment, argv, heap/stack, child processes, shell history or
  copies written elsewhere in the guest — plus freed heap/page-cache copies of
  secret bytes in guest RAM. Clearing the agent map does not zero every byte of
  guest memory. Snapshots are plaintext memory+disk images at rest, so protect
  the data dir.

`--allow-secrets-in-snapshot` on `flintvm snapshot`, `flintvm workspace stop` or
`flintvm workspace fork` overrides the refusal (emits a `snapshot.warning` event
and logs a warning) and proceeds even though secrets may remain in the
snapshot. Treat that snapshot as secret-bearing.

## Restored processes keep their old connections (important)

`workspace stop` + `start` and every `workspace fork` restore running processes
from a memory snapshot. Their open sockets, database connection pools and
startup-time config are restored **as they were in the source workspace**, so a
forked app can still be talking to the parent's database or holding the
parent's session/config. Restart or reconnect the app in each clone, and pass
new config explicitly:

```sh
flintvm workspace fork demo -n 4 --name-prefix task- \
  --on-fork 'pkill -HUP myapp || (cd /work && ./start.sh &)' \
  --env DB_HOST=postgres-db.internal
```

The hook runs `/bin/sh -c CMD` in each clone after the RNG reseed and before it
reports ready; it sees `FLINTVM_FORK_INDEX`, `FLINTVM_VM_NAME`, `FLINTVM_PARENT`, the
workspace secrets and the overrides written to `/run/flint/env`. A non-zero
exit fails the fork and rolls back the clones. `flintvm snapshot` and `flintvm fork`
support the same `--on-fork`/`--env` flags; snapshot records defaults for later
forks, while fork overrides them for that clone. The hook needs a current guest
agent (`on-fork` feature) — rebuild old images with `flintvm pull IMAGE --refresh`.
Plain forks of an old-agent image (without `--on-fork`/`--env`) still work in
VMGenID-only mode with a warning; set `FLINTVM_STRICT_RESEED=1` to reject them.

## Fork parallel attempts

```sh
flintvm workspace fork demo -n 4 --name-prefix task-
```

With a writable host mount, add `--allow-shared-writes` (all clones will see the
same host directory); read-only mounts fork without the flag.

```
NAME              STATE    PORTS  BOOT
task-rosy-tapir   running  -      103 ms
task-clever-swan  running  -      104 ms
task-quiet-moth   running  -      105 ms
task-jolly-quail  running  -      104 ms
forked 4 VMs from workspace demo in 158 ms · secrets cleared
```

Each clone is a normal VM with its own disk and `/work`; `flintvm workspace exec`,
`diff` and `pull` accept the fork names. Make a different attempt in each:

```sh
for f in task-rosy-tapir task-clever-swan task-quiet-moth task-jolly-quail; do
  flintvm workspace exec "$f" -- sh -c 'cd /work && ...'
done
```

`workspace fork` checkpoints the workspace's current state; a `ws-fork-*`
snapshot stays until the last dependent clone is removed (then it is GC'd, and
`flintvm snapshots prune` / `flintvm workspace gc` also clean orphans).

## Inspect and pull the best attempt

Forks are VMs. You can use `workspace exec`, `workspace diff` and
`workspace pull` with their names. After checking the result, remove a fork
with `flintvm rm -f NAME` before removing its parent workspace.

```sh
flintvm workspace diff task-clever-swan
```

```
diff --git a/attempt-2.txt b/attempt-2.txt
new file mode 100644
index 0000000..809b6d6
--- /dev/null
+++ b/attempt-2.txt
@@ -0,0 +1 @@
+attempt-2
```

```sh
flintvm workspace pull task-clever-swan --branch attempt-2
git -C /tmp/guide-repo show attempt-2:attempt-2.txt
git -C /tmp/guide-repo status --porcelain
```

```
✓ pulled task-clever-swan → branch attempt-2 (4a6d0541d1dc) in /private/tmp/guide-repo
attempt-2
```

`pull` commits the guest tree if needed, bundles it and fetches a new branch in
the host repo. It only writes refs — the host working tree and current branch are
untouched (`status --porcelain` is empty above). If the workspace was created
with `--mount .:/work`, `pull` instead reports that the host directory is
already the source of truth.

## Secrets and ports at runtime

```sh
flintvm workspace secrets set demo GITHUB_TOKEN=ghp_demo
flintvm workspace secrets ls demo
```

```
✓ demo secrets: ANTHROPIC_API_KEY GITHUB_TOKEN
ANTHROPIC_API_KEY
GITHUB_TOKEN
```

`set`, `unset` and `ls` update the 0600 file and push the full set to a running
agent immediately (a paused workspace is resumed for the update). Listings and
events contain names only; values are never printed.

`flintvm workspace create … -p 8080:80` ties a host forward to the workspace. It
is bound on create/start (127.0.0.1 by default; pass `-p [ADDR:]HOST:GUEST` to
bind another address, which prints a one-line non-loopback warning), closed on
stop and re-bound on resume. A request to a forwarded port on an idle-paused
workspace resumes it transparently:

```sh
flintvm workspace create portws --image agent --idle 1 -p 8080:80
curl http://127.0.0.1:8080/   # first request resumes the paused workspace
flintvm port add portws 9090:9090       # live on a running VM
flintvm port ls portws
flintvm port rm portws 9090
```

Workspace forks and plain forks can publish ports too:
`flintvm workspace fork NAME -n 3 --publish 8081+:3000` gives clone i host port
`8081+i` (the same pattern works on `flintvm fork SNAP`); the fork fails up front
if any host port is taken and prints the mapping per clone. Forks without
`--publish` start with no forwards so siblings never contend for a port.
`flintvm ls` shows a `FROM` column (`snap:web-base` / `ws:blog`) and `flintvm ls
--tree` nests forks under their source VM; `flintvm rm` reports any snapshots
removed with the VM.

## Stop, resume and disk accounting

```sh
flintvm workspace stop demo      # snapshot memory+disk; ~20–50 ms resume
flintvm workspace start demo
```

```
✓ demo  warm (snapshot ws-state-1797275368876)
✓ demo  running · started in 26 ms
```

`--cold` stops the VMM and keeps only the disk (the guest is synced and the
snapshot's disk is materialised first). Use it when you want a fresh boot with
the same files. `flintvm workspace ls --size` shows allocated bytes (VM dir,
snapshots and stored secrets); `flintvm workspace gc` deletes orphan
`ws-fork-*` snapshots and stale secret dirs and prints the same report:

```
NAME  STATE    IMAGE   CPUS  MEM      SIZE       REPO        AGE
demo  running  ws-git     2  512 MiB  189.7 MiB  guide-repo  0s

$ flintvm workspace gc
nothing to prune
NAME  SIZE       SNAPSHOTS
demo  189.7 MiB          2
```

Idle auto-pause applies to every VM kind (plain `run` VMs, `fork` clones and
workspaces) and is off by default; enable it per VM/workspace with `--idle 30m`
(`0` disables), or globally with `FLINTVM_IDLE_PAUSE_SECS=1800` /
`flintvm daemon config set idle_pause 30m`. Forks inherit the source VM's setting
unless `--idle` overrides it. The default stays off for plain VMs because a
`run -d` service waiting for requests looks idle; a fleet of throwaway forks is
the case to set `--idle` (or the global default).

"Idle" means no explicit guest use (exec, shell, `logs -f`, connect, file
ops, workspace ops, MCP calls), no followed console or active port-forward
client, no guest CPU above the 5% threshold, and no guest network bytes/open
connections. Paused VMs show `paused (idle)` in `flintvm ls` / `inspect` and
resume transparently on the next guest request or forwarded connection. Idle
pause is a vCPU park, not a snapshot: memory, fork copy-on-write pages and
agent-held secrets are untouched. Workspaces with up to 4 vCPUs warm-stop,
resume with running processes intact, and fork; 5+ vCPUs are refused.

## Driving workspaces from an agent: `flintvm mcp`

`flintvm mcp` is a stdio MCP server exposing `workspace_create`,
`workspace_exec`, `workspace_read_file`, `workspace_write_file`,
`workspace_fork`, `workspace_diff`, `workspace_pull` and `workspace_rm`.

```sh
claude mcp add flintvm -- flintvm mcp
```

For opencode (`opencode.json`):

```json
{
  "$schema": "https://opencode.ai/config.json",
  "mcp": {
    "flintvm": { "type": "local", "command": ["flintvm", "mcp"], "enabled": true }
  }
}
```

`workspace_write_file` uses the daemon's streaming upload path, so files larger
than the old 2 MB JSON body limit work (a 3 MB MCP write is covered by e2e).

## Metadata-heavy workloads on a live mount

virtio-fs is ideal for sequential I/O and warm metadata, but every metadata
operation is a synchronous FUSE round trip to the Mac. On this M1 Pro, a serial
shell loop creating **2,000 files** in `/work` (host wall time, median of 7 runs,
~5 ms CLI baseline subtracted) measured:

| Workspace mode | 2,000 file creates | Per file |
|---|---|---|
| Live mount (`--mount .:/work`, virtio-fs → APFS) | **532 ms** (484–535 ms) | ~0.26 ms |
| Clone mode (`--repo`, guest ext4) | **27 ms** (21–27 ms) | ~0.011 ms |

Measured with host load ~4 and another lane's build VM running (the per-file
cost matches the VMM lane's quiet-window ~0.2–0.3 ms per FUSE metadata op, so
the comparison is conservative). Large sequential
I/O is the opposite: the VMM lane measured 1–2 GiB/s write+fsync and 5+ GiB/s
direct read from the host page cache. If a workload creates thousands of tiny
files (`npm install`, `cargo fetch`, build caches), clone mode — or a cache mount
for those directories — is ~20× faster for metadata; the host directory is still
the simplest way to edit live.

## Limits

- Workspaces are limited to 4 vCPUs because warm stop/fork use snapshots
  (5+ vCPUs are refused with a clear error; plain VMs support up to 8).
- Memory/disk snapshots are plaintext. Pre-snapshot scrub is fail-closed: it
  clears and confirms the agent's managed map and `/run/secrets` (or refuses
  the snapshot/fork/warm stop unless `--allow-secrets-in-snapshot`). It cannot
  remove copies already held by running processes (env/argv/heap/children),
  files they wrote elsewhere, or freed bytes still in guest RAM or page cache.
- `--image agent` needs network access on first use to build the image; after
  that it is cached under the name `agent` (`flintvm pull agent` returns it).
