# Epics

Epic 1 is the primary goal of the project. Epic 2 reuses its pieces.

## Epic 1 — Local agent workspaces

> As a user, I want to be able to create isolated agent workspaces in
> Firecracker-style VMs on my personal Mac.

flint-only; no hatchway required.

**Already true (0.3.10):** ~120 ms boots, ~19 ms restores, copy-on-write forks,
OCI images, exec/shell/cp, port forwards, userspace networking without sudo,
Docker inside guests, labels, snapshots, events.

**Missing, in priority order:**

1. **Workspaces as a first-class object.** `flintvm workspace create NAME [--repo PATH|URL]
   [--image agent]`: a named, persistent VM with the project inside it, that survives
   restarts and can be stopped/resumed cheaply. `flintvm workspace ls/shell/exec/stop/rm`.
2. **Project files in the guest.** Host directory sharing (virtio-fs, `-v ./repo:/work`)
   for live editing, plus a clone mode (repo copied/cloned in, results pulled back as a
   branch or patch) for full isolation.
3. **An agent image.** Ubuntu arm64 with git, build tools, Node, Python and the common
   coding-agent CLIs (Claude Code, Codex, opencode, …), with `/etc/flint` defaults so
   `flintvm workspace create --image agent` is ready to run an agent.
4. **Secrets and credentials.** Inject API keys / git credentials per workspace without
   writing them to the image or the snapshot; never into forks unless asked.
5. **Egress policy.** Per-workspace network modes: full, allowlist (domains/CIDRs), none.
   Enforced in flintvm's userspace gateway, so an agent can't exfiltrate beyond its list.
6. **Fork per task.** `flintvm workspace fork NAME -n 4` to run parallel agent attempts
   from one warm state; `flintvm workspace diff` / pull results from a fork.
7. **Resource limits and idle handling:** CPU/memory caps, auto-pause idle workspaces
   (pause/resume is <1 ms), disk quotas.
8. **Agent-facing control:** an MCP server (or documented API) so an agent on the host can
   create/drive workspaces itself.

## Epic 2 — Mac as a hatchway host

> As a user, I want to be able to attach my Mac as a runner in hatchway, so I can
> remotely schedule runs on it.

Lives mostly in hatchway (driver + hub). flintvm stays independent.

**Done (local):** vmd-flint adapter over flintvmd's public API; runner daemons build on
macOS; stock hatchway CLI creates/SSHes/copies/removes boxes on a Mac runner.

**In flight:** personal hosts (owner-only placement, arch default-deny, owner-on-join
enrollment) → production merge → this M1 as the first personal host on hatchway.run.

**Missing:** self-serve `hatchway hosts connect`; sessions and jobs; checkpoint/fork/nap;
an arm64 hatchway base image; reliable install/upgrade of the Mac side (launchd,
flintvm releases); host health/capacity in the hub.

**Shared work:** Epic 1's agent image, secrets and egress policy are the same pieces
hatchway boxes on a Mac need, so they should be built once in flintvm and reused.
