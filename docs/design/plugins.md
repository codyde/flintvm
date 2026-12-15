# Publisher-hosted plugins for flintvm

**Proposal · v1 · macOS 15+, Apple silicon.** Uses the target names `flintvm`,
`flintvmd` and `~/.flintvm`. Current source and linked docs still say `flint`,
`flintd` and `~/.flint`. The plugin API, commands and example release below are
proposed, not shipped.

## Decision

Make `flintvm plugin install hatchway` resolve a signed, publisher-hosted
TOML manifest, show one local consent screen, open one browser approval and
return when the Mac is online. No separate CLI download, copying tokens, editing
plists, starting a second VM daemon or running `sudo`.

* **flintvm owns local lifecycle.** Verify, plan, stage, broker credentials,
  supervise per-user jobs, check readiness, roll back and remove. One existing
  flintvmd owns the VM budget, images and VM state.
* **The publisher owns the integration.** It ships native executables, login
  and enrolment logic, config consumers and signed releases. No publisher crate,
  protocol, hostname, special-case command or mandatory registry in flintvm.
  A short name is a lookup, never a built-in installer.
* **Trust the publisher as native software.** A scoped daemon API limits what
  remote operations can do through a cooperating adapter. It does not sandbox
  malicious code running as the Mac user. This distinction belongs on screen.

The acceptance test: on a fresh supported Mac with flintvm installed, approve
once in the browser, create and exec in a personal box from the hub, push a
config change and see its acknowledged version, log out and back in, upgrade
without signing in again, then remove. A pre-existing local workspace must
never appear in the hub or have its settings changed.

## What the user sees

```text
$ flintvm plugin install hatchway
hatchway 1.2.0 · hatchway.run · verified publisher SHA256:7a…91 (example)
Native software runs as you, at login. Install only if you trust this publisher.
Files   ~/.flintvm/plugins/hatchway/ (binaries, plists, config, audit DB, logs)
Run     hatchway-host login/enrol; revoke on removal
Agents  configd → vmd-flint → vmlink; restart on failure; reuse flintvmd
Remote  hatchway.run:443 (downloads, browser login, enrolment, pinned hub link)
        Hub can run commands, read/write files and manage its own boxes.
        Reports host capacity, box state and config acknowledgements.
VMs     Up to 4, 2 CPUs each, 4096 MiB total; pinned runner image
        start/stop/delete, logs, snapshot/fork, guest jobs, SSH on loopback
        guest egress: dev; events: ready/stopped/removed
Keys    One-use enrolment grant; Keychain: runner identity, provider keys,
        telemetry token. No access granted to workspace secrets.
Config  Hub may set model keys/upstream, box limits and telemetry settings;
        reload vmd-flint. No model gateway or telemetry exporter in this release.
Host network destinations are declarations, not an OS firewall.
Install and enable at login? [y/N] y
Verified 4 programs and 1 guest image. Local checks passed.
Opening https://hatchway.run/device — confirm code HDQK-BJRT
✓ Enrolled ada-studio · connected · configd ready · config v12 applied
  flintvm plugin status hatchway
```

Render this from the **resolved plan**, including actual fingerprints (full
in the real UI), exact versions, domains, limits and negative capabilities.
`--plan` prints the complete argv, env, paths, per-service grants, hashes,
network destinations and generated job definitions without executing code,
starting jobs or authenticating. Include core login persistence if newly
needed. Never let publisher prose replace computed permissions. Escape control
characters in all untrusted output.

```text
$ flintvm plugin install hatchway
… browser approved, enrolled ada-studio …
error[service_unready]: configd did not report ready in 15s
Stopped staged jobs. Enrolment retained; no remote work admitted.
hint: flintvm plugin logs hatchway --service configd
      flintvm plugin install hatchway   # resume with the same identity

$ flintvm plugin upgrade hatchway
hatchway 1.2.0 → 1.2.1 · same signer · grants unchanged
Draining the link; 2 running boxes stay on flintvmd.
✓ Switched agents · reconnected ada-studio · config v12 · healthy

$ flintvm plugin upgrade hatchway
hatchway 1.2.1 → 1.3.0 · new destination: telemetry.example.org:443
New credential reader: exporter → telemetry-token
Accept these changes? [y/N] n
Kept 1.2.1 running.
```

| Command after `flintvm plugin` | Contract |
|---|---|
| `install NAME [--set key=value] [--plan]` | Resolve, validate and converge. Same release and settings: verify/repair, no duplicate jobs or enrolment. Already healthy: no-op; use `upgrade` for new releases. |
| `install URL --publisher-key KEY` | Same path without the index; HTTPS and independently obtained public key required. |
| `ls` | Local inventory, version, publisher, state and last known health. No network. |
| `status NAME` | Desired vs actual jobs, probes, identity label, last contact, config version, grants, retained data and next action. |
| `logs NAME [--service ID] [--tail N] [-f]` | Bounded, rotated, redacted structured logs; never dump config, auth frames or guest output. |
| `auth NAME [login\|status\|logout]` | Default login/repair. Logout drains, disables reconnect, revokes remote identity and forgets keys; keeps installed files and VMs. |
| `upgrade NAME [--plan]` | Explicit, verified update; show changes before interruption. |
| `rm NAME [--purge]` | Disable, unenrol and remove managed software and keys. Show retained data; purge local plugin data only after confirmation. |

Support `--json` on reads and plans, structured `code/error/hint` failures
and nonzero exits per [CLI conventions](../CLI.md). Noninteractive installs
may accept an exact reviewed plan digest; never silently accept new grants or
send codes to CI logs. Browser unavailable? Print the verification URL and
code on the controlling terminal. No bare-name execution, PATH discovery,
remote install via MCP or automatic installation on VM creation.

## Manifest v1

One signed release describes the whole desired installation. This example
uses **illustrative URLs, key, digests, versions, executable flags and health
reports**. Hatchway must publish real values and implement the adapter modes.
The signing key is repeated for inspection; it cannot authenticate itself.
All four programs are independent, final signed Mach-O files. The image is a
publisher-built arm64 guest disk with flint-agent, the runner's guest agent
and SSH support, not an assumption that stock `alpine` contains them.

```toml
schema = 1
name = "hatchway"
version = "1.2.0"
release = 12
min_flintvm = "0.3.0"
plugin_api = 1
description = "Connect this Mac as a personal host"

[publisher]
id = "run.hatchway"
website = "https://hatchway.run"
minisign_key = "RWQAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"
team_id = "EXAMPLE123"

[[artifacts]]
id = "host"
kind = "executable"
target = "aarch64-apple-darwin"
url = "https://hatchway.run/releases/1.2.0/hatchway-host"
sha256 = "1111111111111111111111111111111111111111111111111111111111111111"

[[artifacts]]
id = "vmd-flint"
kind = "executable"
target = "aarch64-apple-darwin"
url = "https://hatchway.run/releases/1.2.0/vmd-flint"
sha256 = "2222222222222222222222222222222222222222222222222222222222222222"

[[artifacts]]
id = "vmlink"
kind = "executable"
target = "aarch64-apple-darwin"
url = "https://hatchway.run/releases/1.2.0/vmlink"
sha256 = "3333333333333333333333333333333333333333333333333333333333333333"

[[artifacts]]
id = "configd"
kind = "executable"
target = "aarch64-apple-darwin"
url = "https://hatchway.run/releases/1.2.0/rungate-configd-mac"
sha256 = "4444444444444444444444444444444444444444444444444444444444444444"

[[artifacts]]
id = "runner"
kind = "guest-ext4"
target = "aarch64-unknown-linux"
url = "https://hatchway.run/releases/1.2.0/runner-arm64.ext4"
sha256 = "5555555555555555555555555555555555555555555555555555555555555555"

[config.host_name]
type = "slug"
default_from = "local-hostname"
max_length = 32

[config.max_boxes]
type = "integer"
min = 1
max = 4
default = 4

[config.log_level]
type = "enum"
values = ["warn", "info"]
default = "info"

[auth]
kind = "delegated-device-v1"
artifact = "host"
login_args = ["login", "--protocol", "1"]
revoke_args = ["revoke", "--protocol", "1"]
origin = "https://hatchway.run"
scopes = ["personal-host:enrol"]
timeout_seconds = 600
outputs = { label = "slug", pins = "sha256-list" }

[[credentials]]
id = "runner-identity"
writer = "auth"
readers = ["vmlink"]

[[credentials]]
id = "model-keys"
writer = "configd"
readers = []

[[credentials]]
id = "telemetry-token"
writer = "configd"
readers = []

[permissions]
host_outbound = ["hatchway.run:443"]
inbound = []
reports = ["host-capacity", "box-state", "config-ack"]
remote_config = ["llm.env", "limits.conf", "otel.env", "otel-daemons.env", "llm.upstream"]
reload = ["vmd-flint"]

[flintvmd]
service = "vmd-flint"
scope = "owned"
operations = [
  "health", "vm.list", "vm.inspect", "vm.create", "vm.start", "vm.stop",
  "vm.remove", "vm.logs", "vm.exec", "vm.files.read", "vm.files.write",
  "snapshot.list", "snapshot.create", "snapshot.remove", "vm.fork",
  "guest.connect", "guest.tcp", "events.read"
]
events = ["vm.ready", "vm.stopped", "vm.removed"]
guest_vsock_ports = [1024]
guest_tcp_ports = [22]
forward = ["127.0.0.1:auto:22"]
max_vms = "${config.max_boxes}"
max_cpus_per_vm = 2
max_total_mem_mib = 4096
images = ["runner"]
egress = ["dev", "none"]

[flintvmd.defaults]
image = "runner"
egress = "dev"
env = { CI = "1" }

[[files]]
path = "config/link.toml"
format = "toml"
mode = "0600"
data = { name = "${auth.label}", hub_addr = "hatchway.run:443", hub_pins = "${auth.pins}", identity_ref = "runner-identity", vmd_socket = "${run}/v.sock", configd_socket = "${run}/c.sock", applied_state = "${state}/applied.json", hub_credentials_backend = "disabled", policy = { allow_exec = true, exec_scope = "owned" } }

[[services]]
id = "configd"
artifact = "configd"
args = ["serve", "--socket", "${run}/c.sock", "--state", "${state}/node"]
env = { RUST_LOG = "${config.log_level}" }
restart = "on-failure"
throttle_seconds = 10
health = { kind = "report", expect = "ready", timeout_seconds = 15 }

[[services]]
id = "vmd-flint"
artifact = "vmd-flint"
after = ["configd"]
args = ["--plugin-api", "1", "--listen", "${run}/v.sock", "--db", "${state}/audit.db", "--default-image", "runner", "--limits", "${state}/node/limits.json"]
env = { RUST_LOG = "${config.log_level}" }
restart = "on-failure"
throttle_seconds = 10
health = { kind = "report", expect = "daemon-ready", timeout_seconds = 20 }

[[services]]
id = "vmlink"
artifact = "vmlink"
after = ["vmd-flint", "configd"]
args = ["run", "--config", "${config_dir}/link.toml"]
env = { RUST_LOG = "${config.log_level}" }
restart = "on-failure"
throttle_seconds = 15
health = { kind = "report", expect = "connected", timeout_seconds = 60 }

[upgrade]
strategy = "drain-and-replace"
drain_seconds = 30
retain_previous = 1
state_schema = 1

[uninstall]
revoke = true
retain = ["state/audit.db"]
```

### Compile, don't interpret

1. Parse strictly with size/count limits. Reject unknown fields, duplicate IDs,
   missing dependencies, cycles, mismatched targets, unsupported required
   features and daemon/CLI versions **before login**. Names and service IDs:
   `[a-z][a-z0-9-]{0,31}`. One install per name, user and default daemon.
   Refuse custom socket/data-dir combinations in v1 rather than persisting
   accidental environment overrides across logins.
2. Resolve defaults, saved settings, then explicit `--set`. Only declared,
   non-secret, typed fields. Slugify the local hostname, show it before sending,
   allow override. A whole `${…}` value preserves type (including arrays);
   embedded interpolation is string-only. No recursive expansion, shell,
   environment lookups, executable templates or auth outputs in URLs, paths,
   grants or argv. Only validated public auth outputs go into typed file data.
   Serialize TOML and plists with libraries, never string concatenation.
3. Root is `~/.flintvm/plugins/<name>/` (`0700`, umask `077`). Keep signed
   receipts, resolved plan, consent digest, generation journal, `releases/<n>/`,
   `config/`, `agents/`, `state/`, `logs/` and `r/` there. `${state}`,
   `${config_dir}` and `${run}` are absolute paths to those subdirectories.
   Files default `0600`, verified executables `0500`. Restrict file targets
   to `config/`; manager owns jobs, releases and metadata. Use directory-FD
   relative operations, exclusive creation, no symlinks/hard links or `..`,
   atomic rename and fsync. Preflight the Darwin `sockaddr_un` limit (104
   bytes including NUL); use short basenames, fail early with the offending
   path. No fallback to predictable shared `/tmp` sockets.
4. Each service is a constrained LaunchAgent template. Generate label
   `org.flintvm.plugin.<name>.<id>`, `ProgramArguments` pointing to the
   **core launcher** with installation ID, generation and service ID,
   `RunAtLoad=true`, `KeepAlive={SuccessfulExit=false}` for `on-failure`,
   and `ThrottleInterval`. The launcher validates the active receipt,
   verifies the executable, gets private IPC handles and spawns the approved
   absolute argv in a clean environment. Allow only safe declared env keys;
   forbid `DYLD_*`, `PATH`, socket overrides and secret values. Bound restart
   loops; after five failures in two minutes mark failed and stop retrying.
   No arbitrary plist keys, scripts or post-install commands.
5. `launchctl bootstrap gui/$UID <absolute-plist>` loads jobs from `agents/`;
   `bootout` uses the exact owned label. Refuse label collisions. A custom
   path alone **does not persist across login**. Enable the standard per-user
   flintvmd LaunchAgent with consent if needed; have it reconcile enabled
   receipts on login and daemon restart. Only the ordinary core LaunchAgent
   lives in `~/Library/LaunchAgents/`; no plugin files there. Don't remove a
   user-managed daemon on uninstall. Require a GUI login domain, not a system
   LaunchDaemon. Jobs survive terminal exit, not logout or pre-login boot.
   `after` is manager readiness ordering, not launchd dependency semantics;
   services must reconnect after independent restarts.

Keychain items and flintvmd-owned VM/image records are native core resources,
not alternate locations for plugin files. A dedicated plugin image registration
accepts only the verified guest artifact, by digest, through the manager.
Never mount publisher disks on the Mac. Bind aliases per installation and
retain referenced versions for existing VMs. Refuse install if runtime assets,
free space or image compatibility checks fail.

## Trust and lifecycle

### Resolution and signing

Use detached **minisign** signatures over exact manifest bytes at
`<manifest-url>.minisig`. A small, separately signed index maps a short name
to a stable HTTPS URL and full publisher key. Example data, not code:

```text
hatchway → https://hatchway.run/flintvm/plugin.toml, <publisher public key>
```

Publish index trust roots with flintvm. Require signed, expiring, monotonically
versioned index/revocation metadata for indexed installs and upgrades. An
explicit URL plus out-of-band key works without listing or contacting the
index. Verify before using any manifest field, match name/key/identity,
check platform and API, then pin URL, publisher, key, team, release counter,
manifest digest and artifact digests locally. Never follow an index remap
for an installed plugin. Key rotation requires old and new signatures plus
explicit approval; a compromised old key requires independently verified
re-pinning. Reject lower counters or same-counter different bytes. A fresh
URL install cannot detect a replay without an independent minimum release;
publish a signed freshness feed or distribute a pinned digest for that case.

Download only HTTPS artifacts named in the verified plan, without ambient
credentials, cross-origin redirects or unbounded bodies. Stream to private
staging, enforce type/size and SHA-256 before use. Check architecture, Apple
Developer ID/team and Gatekeeper assessment for host code; require notarized
releases and preserve quarantine. Recheck on launch. No archives, package
managers, shell wrappers or transitive downloads. Host code signing policy
raises the cost for small publishers; test the exact distribution path on a
clean Mac before freezing it.

Compared with `curl | sh`, a compromised download host alone cannot change
what runs. Users see a plan before any publisher code runs, can audit exactly
which bytes ran, and can disable a known set of jobs and grants. Signatures
authenticate origin, not intent. Neither a receipt nor `0600` protects against
a malicious same-UID process. The [VMM sandbox](../SECURITY.md) covers the
VMM, not these agents. The runtime itself currently targets trusted workloads;
personal hosts must not be advertised as safe public multi-tenant runners.

### Installation, upgrades and recovery

Take a per-install lock. Journal transitions with a stable random installation
ID, release generation and non-secret remote operation ID:

```text
planned → consented → staged → enrolled → starting → active
                                    ↘ disabled / needs-auth / degraded
active → draining → switching → active (new or restored generation)
any installed state → disabling → removed [remote-revoke-pending]
```

* Resolve and check prerequisites; consent binds the normalized plan and
  signed bytes. Stage and verify all downloads before browser login.
  Reserve credentials, enrol, render config, register grants, start jobs in
  order and require positive probes. Admit remote requests only after the
  local stack and initial config negotiation succeed. No config assigned is
  valid; a rejected required document is not. `install` returns nonzero with
  a repair action if the hub cannot confirm readiness.
* On cancellation before enrolment, discard staging and temporary grants.
  After a successful join, retain a disabled, resumable receipt and Keychain
  identity. Reconcile ambiguous join results by operation ID and public pin
  before retrying. Never mint another host blindly. If reconciliation isn't
  supported, surface the label and require explicit remote cleanup. On crash,
  boot out uncommitted jobs, deny old provisional tokens and recover from the
  journal before launching anything.
* Updates are manual. Stage side by side; diff all capabilities, credentials,
  endpoints, image, settings, executable roles and background activity.
  Require new consent for expansions and login only for changed auth scope or
  invalid identity. Stop accepting new work, drain bounded sessions (abort
  upgrade if busy), stop in reverse order, switch the active generation
  atomically and probe. On failure restore previous verified binaries, config,
  grants and jobs together; retain the highest seen counter. Never roll back
  to revoked code. Reject incompatible state schemas in v1; no arbitrary
  migration hooks. VM disks and live VMs stay with flintvmd.
* Check signed revocations on install, upgrade, login and periodically while
  online; cache newest valid decisions. Support key, manifest and artifact
  revocation. On a match cut grants and streams, disable jobs, block relaunch
  and show remediation; **do not run a revoked uninstaller**. Offline, show
  last check and stale status; keep known-good installs usable, block new
  indexed changes with expired metadata. Direct installs need a separately
  pinned revocation source or manual disable/removal; no promise of immediate
  offline revocation.
* Removal first fences the installation, revokes daemon sessions and stops
  jobs. Attempt remote revoke via the approved helper if safe, then delete
  Keychain items, config, jobs, binaries and unreferenced image registrations.
  If offline, keep only a non-secret pending-revoke receipt plus explicitly
  retained data; show the remote removal command. Never block local removal
  on the hub. Enumerate remaining boxes and snapshots, stop running boxes
  with explicit acknowledgement and leave them under local user control.
  `--purge` does not delete VM disks. A reinstall gets a new ID and cannot
  silently reclaim old boxes. Report removal failures and make retries safe.

## Authentication: delegate the protocol, standardize the handoff

**Choose a signed `plugin-binary login` adapter for v1.** Hatchway's
`crates/hatchway/src/hub.rs` already POSTs JSON to `/api/device/start` and
`/api/device/poll`, handles `pending`, `slow_down`, denial and expiry, and
returns a `token`. This isn't a drop-in RFC 8628 token endpoint. A manifest
HTTP scripting language would also have to express identity generation,
join, pin verification and recovery. Add a first-class RFC 8628 driver later
if multiple publishers need it.

The CLI runs the verified helper with a private inherited socketpair, no
terminal input, no inherited API tokens and no flintvmd capability. Exchange
bounded length-prefixed JSON frames (`u32` big-endian, 64 KiB max, protocol
version 1). Sample **public** messages:

```json
{"op":"login","installation":"i_42","config":{"host_name":"studio"}}
{"op":"verify","uri":"https://hatchway.run/device","code":"HDQK-BJRT","expires_in":600}
{"op":"enrolled","outputs":{"label":"ada-studio","pins":["sha256:<64 hex>"]}}
```

Only flintvm displays the code and opens a matching HTTPS origin (no
userinfo, unexpected ports or redirects under CLI control). The helper polls
with backoff and deadline. Cancel kills the helper and closes its channels.
Secret `put`/`get` frames are separate typed operations, never printable
events. Reject unknown IDs, readers, outputs, oversized values or an
unexpected second verification. Require a terminal success frame and clean
exit. Sanitized error codes, not raw HTTP bodies or stderr, reach logs.

### Personal-host exchange

1. Hatchway requests a short-lived grant limited to enrolling this personal
   host. Browser shows account, hub and Mac name. **Hub change:** today's
   device flow returns an API token; don't silently substitute a general
   account token for the advertised scope.
2. Helper calls `POST /api/me/runners/join-token` with the name. The hub
   must enable personal runners (`VMHUB_PERSONAL_RUNNERS=1`). Use the
   returned label, generate the link identity in memory, durably store it
   via the broker **before** joining, then send its public pin and label to
   `POST /api/runners/join` with the one-shot token. Record all validated
   `hub_pins` for link rotation. Discard login and join tokens immediately.
   Do not change the user's default host.
3. `vmlink` reconnects with the runner identity and pinned hub certificate,
   never the user's API token. No recurring OAuth refresh is needed here.
   Renew the runner credential through the hub's authenticated rotation
   protocol when supported; until then expiry/revocation means `needs-auth`,
   no reconnect loop, and `flintvm plugin auth hatchway`. Require a fresh
   approval before changing accounts. Prefer identity-authenticated self
   revocation; today `DELETE /api/me/runners/{label}` needs user authority.
   If unavailable, guide the user to `hatchway hosts rm <label>` or the hub.
4. For publishers needing refresh, add a declared `refresh_args` helper role
   with exclusive access to its refresh item. Broker serializes refresh before
   expiry with jitter, rotates Keychain entries atomically, and hands only
   short-lived access tokens to named services. Retry transient failures
   until expiry; invalid grant means `needs-auth`. Never open a browser in
   the background. Reject refresh declarations until this role ships.

### Keychain and daemon delivery

Use the user's non-synchronizing login Keychain, item per
`(publisher key fingerprint, installation ID, credential ID, generation)`,
restricted to the signed core broker where macOS permits. Authenticate the
core launcher to the broker using peer audit identity and code requirement,
check the expected managed job/generation, and pass a per-child private
channel by inherited FD. Never accept a service name alone as authority.
Constrain broker methods by the approved reader/writer table; do not expose
generic Keychain lookup. Prefer signing handles where the identity library
supports them, otherwise transfer key material to the sole reader in memory.
Rotate by writing a new item then committing a reference; clean up abandoned
generations. Locked or denied Keychain access pauses startup with a clear
`doctor` action. No plaintext fallback.

No credentials in argv, env, generated files, logs, audit rows, receipts,
workspace `secrets.json`, snapshots or guest image layers. This requires new
Hatchway identity loading instead of `identity.pem`, disabling or replacing
file-backed box credentials, and disabling automatic `id_ed25519` generation
in plugin mode unless separately brokered. Never read the user's SSH keys.
For model and telemetry data, `readers = []` means storage only. Adding a
consumer requires an explicit new grant.

## The flintvmd boundary

Today the [daemon API](../CLI.md) is HTTP/1.1 over a `0600` Unix socket.
There is no bearer-token boundary. Passing that path with a token header
would grant the whole daemon. Add a **separate restricted listener** and
authorization layer; never pass the administrative socket, database,
VMM control socket or vsock path to a plugin.

```text
hub ⇄ vmlink ── private IPC ── vmd-flint ── scoped HTTP ── flintvmd → VMs
        │                          ↑                         │
        └── NodeConfig → configd   └── owned events ─────────┘
core launcher/broker → per-service private FD: status, keys, session renewal
```

* The manager registers an approved installation record. The launcher obtains
  a random, short-lived opaque capability for the one declared daemon client;
  deliver it via FD, never a token file. Bind server-side to installation,
  service, generation, grants and expiry (e.g. five minutes). Authenticate
  every request including upgrades; renew via the private channel. Revoke on
  disable, generation change or daemon restart. Close outstanding streams on
  revocation, enforce bounded lifetimes and reconnect after restart.
* Expose a deny-by-default subset of `/v1` using typed handlers with a
  principal, **not** a string-prefix proxy. Resolve IDs, aliases, snapshot
  sources and children in the principal's namespace. Persist immutable owner
  IDs in daemon state on create, propagate on fork and snapshot, and enforce
  ownership transactionally on reads, writes, force deletes, lists and
  restores. Missing/foreign objects look alike. Mutable `hatchway.owner`
  labels are useful to the adapter, never authorization. Remote user/box
  checks still belong to Hatchway (`exec_scope = "owned"`).
* Validate request fields and cap concurrent VMs, CPU, aggregate memory,
  disk/snapshots, stream count and request rates. Always apply the host budget
  from `crates/flintd/src/config.rs` (default 60% RAM) across **all** clients.
  Recheck starts and forks; never relax snapshot CPU or secret-scrub guards.
  Local policy is a ceiling. Within it, explicit validated create fields win
  over plugin defaults, then daemon defaults. Fail on a conflict rather than
  widen egress. Apply env only to guest operations for owned machines.
  Store effective policy with each VM; tightening requires reconciliation
  before readmission. No writes to global `config.json`.
* Restrict images to registered digests, ports to allocated loopback binds
  and guest destinations, and network policy to approved presets. No `full`
  fallback. The adapter currently forces `net: "user"`, imports host paths,
  and uses `/connect` to speak to the flint agent on 5252. Change it to omit
  forced net settings, reject path imports, and use a daemon-mediated
  `guest.tcp` operation to guest port 22. The daemon performs `tcp_connect`;
  **never grant raw 5252**, which bypasses operation checks. Permit raw guest
  1024 only for this image's jobs/sessions; treat it as equivalent to guest
  exec. See [guest protocol](../PROTOCOL.md). No protocol change needed in
  the guest.
* `events.read` subscribes to an allowlisted subset of existing SSE events.
  Emit only owned ID, kind, state, timestamp and a per-subscription sequence;
  strip labels, paths, messages and foreign activity. Filter before emission,
  including after deletion. Bounded queues, disconnect slow consumers,
  reconcile via scoped list on reconnect. No blocking callbacks.
* Services report typed ready/heartbeat/error frames on their private channel.
  Combine with actual job state and bounded active checks (daemon ping,
  IPC round trip, authenticated link, last successful apply). Stale heartbeat
  after 30 seconds is degraded. `flintvm doctor` reads cached state without
  executing publisher diagnostics or waking disabled jobs. Distinguish
  `needs-auth`, `keychain-locked`, `hub-offline`, `config-rejected`,
  `revoked` and `crash-loop`. Report version and names, never values.

**Scope limit:** on today's Mac a native process running as the same user
can discover the main socket or read user files independently. Tokens,
code-signing checks on the broker and private FDs do not fix that. The
restricted listener protects the interface from confused-deputy errors and
remote input, not deliberate bypass by a publisher. If hostile plugins are
in scope, gate distribution on independently tested OS isolation of the
entire process tree (including file, IPC, network and child-process escape
paths), or design a guest-hosted plugin tier. Do not market v1 as such.

**Out of v1:** in-process Rust libraries, arbitrary hooks, host mounts,
host repo import or `workspace pull`, workspace secret APIs, shared writable
forks, global events, arbitrary images/build contexts, daemon config or
shutdown, raw VMM/agent access, non-loopback forwards, host-wide network
filtering, third-party MCP tools and general-purpose plugin dependencies.
Keep existing user workspace [fork → diff → pull](../workspaces.md) and
secret handling independent.

## Hatchway implementation notes (publisher-side only)

### One installer, one enrolment implementation

**Replace the installation part of `hatchway hosts connect`. Do not shell out
to it from flintvm.** Today `crates/hatchway/src/hosts.rs` mints a join token,
copies binaries, resolves a flint distribution, writes PEM/config and wrapper
scripts, and bootstraps three jobs including a private flintd. Calling it
would bypass the plan, duplicate lifecycle and create a second VM store.

Extract device login, personal-host enrolment and revocation into a Hatchway
library used by `hatchway-host`. Make `hatchway hosts connect --name studio`
a compatibility frontend to `flintvm plugin install hatchway --set
host_name=studio`; `disconnect` delegates to removal for managed installs.
Keep fleet list/default and remote removal in Hatchway. Never delegate back
to `connect`. The publisher's helper detects legacy agents and
`~/Library/Application Support/hatchway-host` before a new join (add a
read-only, declared preflight role if needed, or check at login before
requesting a code). Stop with migration instructions. No silent adoption,
second enrolment, cross-store VM move or deletion of a legacy identity.
Provide a publisher migration tool and retain legacy disconnect until tested.

Use `crates/vmd-flint/src/{main,flintd,guest}.rs` as the integration reference:
the older prototype README describes direct VMM supervision. Current code
actually uses daemon HTTP, its own SQLite audit/SSH data, guest file and exec
operations, snapshots, forks and upgraded streams. Add a strict plugin mode
with no fallback to the user's socket, ambient credentials or paths. Test it
against a restricted API fixture before enabling it on a real Mac.

### Configd is a required service, not a successful socket bind

Ship the **Mac** applier from Hatchway's `feat/mac-configd` work as a pinned
artifact. The Linux `crates/rungate-configd` uses privileged paths, peer
UIDs and systemd; port its validation, transactional apply and probes, not
its privilege model. No Linux service names, hub message types or config
allowlists belong in flintvm.

* `vmlink/src/config.rs` currently defaults `configd_socket` to
  `/run/rungate/configd.sock`. Set both sockets explicitly under `r/`, mode
  `0600`, check peer user and intended service, and set an explicit per-host
  applied-state path (currently derived from the PEM parent). No `/etc`,
  `/run`, system LaunchDaemons, shell-sourced env or `sudo`.
* Preserve `handler.rs::apply_config`: one newline-delimited `NodeConfig`
  over UDS, one `ConfigAck`, 120-second client deadline. Bound reads before
  buffering (`MAX_CONFIG_BYTES` = 1 MiB), serialize applies, check matching
  versions and persist the high-water mark only on success. Scope it to the
  enrolled hub and node. Replays are idempotent even if the ack was lost.
  Missing/refused socket currently becomes `NotFound` (404); show degraded,
  not “config applied”. Don't advance on a timeout or partial failure.
* Intersect `linkproto::ALLOWED_FILES` and `RESTARTABLE_UNITS` with the
  Mac's actual capabilities. Validate the whole document first, including
  duplicate names, modes, secret flags, content schema and unit mappings.
  Treat secret-bearing names as sensitive even if mislabeled. Hub strings
  never become filesystem paths, launchd labels, arbitrary env or commands.

| Logical file (shared mode ceiling) | Mac action in this release |
|---|---|
| `llm.env` (`0600`) | Validate provider fields, store in `model-keys` in Keychain, no plaintext env file. |
| `limits.conf` (`0644`) | Parse a finite list of numeric limits into private `limits.json`; `vmd-flint` enforces the tighter of local and remote caps. Reject unsupported systemd syntax. |
| `otel.env` (`0600`) | Validate endpoint against consent, store sensitive payload in `telemetry-token`. No implicit outbound permission. |
| `otel-daemons.env` (`0644`) | Only approved loopback OTLP settings and node ID, private typed config; reject arbitrary env. |
| `llm.upstream` (`0644`) | Enum `local`/`central`; retire local provider keys transactionally on switch to central. |

Map `vmd` to a constrained reload of this installation's `vmd-flint` and
probe it. Never restart `vmlink` while it owes an ack, the core daemon, or
arbitrary jobs. Stage files and Keychain revisions, switch a versioned
pointer, reload and probe, then commit and acknowledge actual applied names
and restarted units. Roll back files, key references and consumers on error;
recover interrupted transactions before accepting new documents.

**Delivery is not consumption.** Advertise supported config and active roles
to the hub. This example stages keys/settings and enforces limits; it does
not ship `vmllmgate` or Alloy. A request requiring those units must fail
clearly, not claim live model access or telemetry. For live use, Hatchway
must ship Mac consumers as additional signed services with explicit readers,
network grants and probes, or implement a hub-forwarded alternative. Do not
send secrets to a storage-only node by default. Confirm the minimum useful
role set before publishing the first manifest.

## Delivery plan and release gates

| Milestone | flintvm repository | Publisher repository | Exit test |
|---|---|---|---|
| 1. Contract and dry run | Strict schema, signed resolution, plan renderer, fixture signer, compatibility checks | Publish test manifest, build reproducible arm64 programs and image, specify Mac role capabilities | A second unrelated sample plugin installs by URL with no core changes; tampering fails before execution. |
| 2. Local lifecycle | Journal, generation switch, launcher, login reconciliation, Keychain broker, auth frames and CLI | Extract helper, narrow device grant, idempotent join/revoke, Keychain identity support | One browser approval; kill installer at each transition, resume with one remote record. |
| 3. Scoped daemon | Owner migration, restricted listener, quota checks, image registration, mediated guest TCP, filtered SSE | Strict `vmd-flint` mode, remove raw socket/path dependencies, validate box image | Two installations and a local workspace cannot cross namespaces through any supported route. |
| 4. End-to-end Mac | Health reporting, doctor, logs, upgrade/rollback, revocation and removal | Mac configd, vmlink paths, limits enforcement, role negotiation, compatibility CLI and migration | Fresh Mac acceptance test, failed apply rolls back, restart survives login, offline removal works. |
| 5. Publish | Signed short-name index, publisher guide, schema validator and security review | Release signing/notarization, support owner, rotation drill and release channel | Independently install via URL and short name; revoke a test build and verify it cannot relaunch. |

Do not list a remote-control plugin before milestones 1–4 pass. Develop
against fake publishers and the fake VM backend; no live publisher account
or repository dependency in flintvm CI.

**Test strategy**

* Unit/property tests: malformed TOML, traversal and link races, Unicode
  collisions, plist escaping, env injection, artifact mismatch, wrong team,
  index replay, key rotation, downgrade and grant-diff completeness.
* Integration: mock device server (slow down, deny, expire, duplicate join),
  locked Keychain, redaction canaries across logs/files/process args,
  concurrent install/remove, crash recovery and failed health rollback.
  Exercise foreign IDs, names, labels, snapshot chains, force flags, raw
  upgrades, event leaks, token expiry and revocation during streams.
* Publisher contract suite: actual link framing, all five config names,
  over-limit documents, unknown units, missing consumer, ack loss, replay,
  failed probe and interrupted key rotation. Confirm the cap changes real
  admission and a successful ack means the advertised effect occurred.
* Apple-silicon release test: clean standard account, spaces/long home path,
  Gatekeeper, GUI session restart, sleep/wake, hub outage, daemon restart,
  legacy install collision, live VM during upgrade and uninstall inventory.
  Verify no admin prompt, global config edits or leaked jobs/keys.

## Risks and decisions needed

1. **Trust model:** Is an explicitly trusted native publisher acceptable
   for v1? If the requirement is containment against malicious plugins, the
   same-UID model is a blocker, not a documentation fix.
2. **First useful host:** Must boxes actually serve model requests and export
   telemetry on day one, or is config delivery plus enforced limits enough?
   Which Mac consumers or central forwarding endpoints exist, and which
   image, egress destinations and capacity defaults should be approved?
3. **Hub support:** Can Hatchway ship enrolment-only grants, idempotent
   join/status, self-revocation and runner rotation? Which production origin
   and link address should the signed release use? Are self-hosted hubs a
   launch requirement? Prefer separate signed plans over free-form redirects.
4. **Existing hosts:** Is explicit disconnect/re-enrol acceptable for the
   first release, or must migration preserve the host label, identity,
   running boxes and snapshots? The private daemon store makes live adoption
   a separate project.
5. **Distribution:** Who operates the signed index and emergency revocation
   channel? Is Developer ID/notarization mandatory for all community
   publishers, or should a separately opted-in development tier follow?
6. **Availability:** Is “online while this user is logged in” sufficient?
   Unattended service before GUI login is outside the no-sudo LaunchAgent
   design. Confirm whether enabling the standard daemon at login is acceptable.

## Decisions (2026-12-15)

Approved by the project owner, with these answers to the questions above:

1. **Trust model:** trusted native publishers for v1, like Homebrew. The
   consent screen says plainly that plugins run as the user; OS-level
   containment (sandbox profiles) is a later phase.
2. **First useful host:** config delivery plus enforced limits is enough for
   v1 (hatchway's Mac configd, merged in rungate #510). Model gateway and
   telemetry export on Mac hosts come later.
3. **Hub support:** hatchway must ship one-use enrolment grants and identity
   revocation before the plugin release; this is a prerequisite.
4. **Existing hosts:** migrate without disconnecting. In-place upgrade via
   `hatchway hosts connect` (rungate #512) keeps the label, identity and box
   disks; the plugin installer must adopt such a host the same way.
5. **Distribution:** the project owner holds the hatchway publisher key and
   the flintvm index key for now, and runs emergency revocation.
6. **Availability:** online while the user is logged in is sufficient for v1
   (per-user LaunchAgents, no sudo).

Build order: after flintvm 0.2.0. flintvm side (manifest, signing,
`flintvm plugin …`) and hatchway side (signed manifest, enrolment grants,
`hosts connect` as a front end) proceed in parallel against this document.
