# Changelog

All notable changes to flintvm (formerly flint) are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and flintvm uses
[Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.4.1] - 2026-12-28

The first release with the changes of 0.4.0, which was tagged but not published.

### Changed

- **Breaking: `COPY` in a Flintfile only reads from the build directory.**
  Absolute paths, `..` and symlinks that lead out of it are refused.
- flintvmd makes its data directory (`~/.flintvm`) accessible to your user
  only, and doesn't start if its run directory (`/tmp/flint-<uid>`) belongs to
  another user.

### Fixed

- File names with a backslash or a quote are stored correctly in images.

### Security

- Pulling or building from a malicious image could run commands on the Mac:
  names in the image reached the script of the tool that writes its disk. They
  are now checked, and that tool can't start other programs.
- An image pinned by digest is refused if the registry sends different content.

## [0.4.0] - 2026-12-28

### Changed

- **Breaking: a new VM no longer reaches your Mac's `localhost` by default.**
  The default network is `full,host:none` instead of `full`, for `run`,
  workspaces, image builds, the API and `flintvm mcp`. Before, `10.0.2.2` in a
  VM reached every service on the Mac's loopback, including ports that other
  VMs publish. To open one port, use `--net full,host:none,host:PORT`; to
  connect VMs, use a named network; `--net full` brings back the old
  behaviour. Existing VMs, forks of existing snapshots and a `net` set in the
  daemon config or passed explicitly (`user`, `full`) are unchanged.
- **`host:none` applies in every mode**, not only in `full`. A CIDR in an
  allowlist that covers `10.0.2.2` among others (`10.0.0.0/8`, `0.0.0.0/0`) no
  longer opens the Mac's `localhost`: use `host:PORT` or `10.0.2.2/32`.
- Restoring a snapshot fails if a shared file that was open in it is no longer
  inside the shared folder.
- VMs on a named network that were started by an older flintvmd reach newly
  started peers again after a restart.

### Security

- A guest with a modified kernel could reach files outside a shared folder
  (`--mount`), with the rights of your user, through `..` in a name or through
  a symlink.
- Restoring a snapshot reopened shared files before the VMM entered its
  sandbox, and without checking that they were still in the shared folder.
- A VMM that was taken over could replace its log, pid or disk files with
  links that flintvmd then followed, and could connect to any Unix socket of
  your user, including flintvmd's.
- In an allowlist policy, whoever runs the DNS of an allowed name could answer
  with `10.0.2.2` and open the Mac's `localhost` to the guest.

## [0.3.11] - 2026-12-23

### Fixed

- **A plugin upgrade no longer takes a VM plugin down when flintvmd isn't
  running.** `plugin install`, `upgrade`, `set` and `restart` start flintvmd
  first, like other flintvm commands. If it can't start, they stop before
  downloading anything and leave the running release alone; before, an
  upgrade stopped it and then couldn't roll back.

## [0.3.10] - 2026-12-23

### Added

- **VM tools in `flintvm mcp`.** Besides workspaces, agents can create, list,
  inspect, update, start, stop, pause, resume, run commands in and remove
  plain VMs (`vm_create`, `vm_exec`, …). Workspace VMs stay out of these
  tools, and summaries leave out environment values and host paths. Connect
  trusted agents only. `vm_update` changes the CPUs, memory and labels of a
  stopped VM without replacing its disk.
- **Plugins may offer a choice of guest images.** A publisher declares image
  profiles (`image_setting`) and what each contains (`capabilities`); you
  pick one before consenting, or with `--set`, and only that image is
  downloaded and granted.

### Changed

- **`plugin install` is easier to follow on a terminal.** The consent screen
  groups what the plugin installs, stores, connects to and may do with VMs, in
  words, and marks full internet access. Downloads and unpacking show a
  progress bar with rate and time left, the login shows its page and code on
  lines of their own, and each service is ticked off as it becomes ready.
  Pipes, logs, `--quiet` and `--json` are unchanged, and so is `--plan`.

## [0.3.9] - 2026-12-16

### Added

- **Plugins may be granted full egress for their VMs.** A plugin declares
  `egress = ["full", …]` under `[flintvmd]` (`min_flintvm = "0.3.9"`);
  without it, `net: "full"` stays refused. It is a grant users consent to:
  the plan shows an `Internet` row ("boxes this plugin creates can reach the
  whole internet (not your LAN or this Mac)"), and an upgrade that adds it
  asks again. `full` covers the other presets. Plugin boxes get
  `full,host:none`: the internet, never the LAN, metadata or loopback
  ranges, and this Mac only on the plugin's declared host ports (plain
  `full` leaves the gateway open, which stays so for your own VMs). If an
  upgrade drops the grant, boxes and snapshots the plugin made with it
  don't start or fork; boxes you adopted into the plugin are unaffected.
- **Network policy `host:none`** closes the gateway (the host's loopback) in
  `full` mode except for `host:PORT` items.

### Changed

- **SHA-256 uses the ARMv8 instructions on Apple silicon** (`sha2`'s `asm`
  feature, runtime-detected; adds `sha2-asm`, MIT). Staging a 5 GiB plugin
  image (1 GiB of data, 98 MiB zstd) on an M1: 18 s → 5.5 s; flintvmd's
  image registration and every other hash speed up the same way.

### Fixed

- Connecting to a guest port where nothing listens could fail as
  `NotConnected` (macOS) or `BrokenPipe` (Linux) instead of "is the guest
  agent listening?", when the VMM's close beat the handshake write.

## [0.3.8] - 2026-12-16

### Added

- **Compressed plugin artifacts.** An artifact may declare
  `compression = "zstd"` with `download_sha256`/`download_size` (the file as
  served) as well as `sha256`/`size` (the decompressed file). flintvm
  verifies the download before decompressing anything, stops at the declared
  size, and verifies the result. The plan shows both sizes.
- **Downloads resume and are not repeated.** Install and upgrade download
  through `~/.flintvm/plugins/.downloads/` (by SHA-256): an interrupted
  download resumes where it stopped (HTTP range request) the next time. An
  artifact identical to one in an installed release (an unchanged guest
  image) is taken from there and re-verified instead of downloaded; before,
  every upgrade downloaded every artifact again.
- **Sparse images.** Guest images and files are written with holes for runs
  of zeros (on APFS, runs of about 16 MiB or more), so a mostly empty 5 GiB
  ext4 image takes about the space its data needs.
- **`kind = "file"` artifacts** (bytes checked by size and SHA-256 only,
  installed read-only with a declared `mode`, never run by flintvm) and
  **`${artifact.ID}`**, an artifact's installed path, in service args, env
  and config files: for a Linux binary a service copies into guests, say.
  The plan shows "file, N bytes, sha256 …, mode …".
- These need `min_flintvm = "0.3.8"`; `plugin sign` and the manifest checks
  refuse less, and every new field is validated. flintvm 0.3.7 and older
  refuse such manifests while reading them, before downloading anything.
  From 0.3.8, a manifest that needs a newer flintvm is refused with "needs
  flintvm X or newer" before its fields are parsed.
- `scripts/plugin-sign.sh hash` streams (large images) and prints all four
  fields for a `.zst` file.

## [0.3.7] - 2026-12-16

### Fixed

- **Plugin requests failed with "flintd closed before sending response
  headers" (the real cause).** The launcher passes each flintvmd connection
  to the plugin with `SCM_RIGHTS` and closed its own copy right after
  sending it. On macOS, the kernel's in-flight descriptor garbage collector
  (it runs whenever any Unix socket closes while descriptors are in flight)
  could then take the connection for garbage while the plugin was receiving
  it, and flush it: the plugin read EOF before any answer, and flintvmd's
  answer failed with "error writing a body" / "connection closed before
  message completed". It needs only concurrent requests, so a plugin making
  several (hatchway's vmd-flint on a 15 s poll) hit it every few ticks; load
  made it worse. The launcher now keeps its copy until the plugin's next
  frame or 5 s. Through the real launcher on an M1: 4,515 of 104,158
  requests failed before, 0 of 3.47 million in 10 minutes after.
- The launcher logs every daemon connection it could not get or pass, with
  the reason, in `logs/launcher.log`.

### Known issues

- In flintvm's own stress test (`brokered_connections_survive_churn`, 10
  minutes against an in-process flintvmd), about one request in 3.5 million
  failed with EBADF on the plugin's read (twice in two runs; none against a
  real flintvmd process, none in production logs, none in a standalone
  kernel test of 23 million passes). It is not the GC flush (that reads
  EOF); the cause is not known yet and is being tracked.

## [0.3.6] - 2026-12-16

### Added

- **`flintvm plugin set NAME KEY=VALUE...`** changes an installed plugin's
  settings: checked against the publisher's bounds, grants they add need
  consent (or `--accept-plan-digest` from `--plan`), only the services
  affected restart, a failure restores the previous values. `plugin config
  NAME` (and `status`) shows each value, whether it was set, and what it
  accepts. `plugin upgrade NAME --set K=V` changes settings along with an
  upgrade; `install --set` on an installed release points to `plugin set`
  instead of silently ignoring it.
- **Plugin VM limits from settings**: `max_cpus_per_vm`,
  `max_total_mem_mib` and `max_disk_gib` may be `"${config.KEY}"`, like
  `max_vms`, naming an integer setting whose bounds fit the limit.

### Fixed

- **Plugin requests failed under heavy load with "flintd closed before
  sending response headers".** flintvmd closed a plugin's connection the
  moment its session expired: mid-request, and also before the plugin had
  sent the request it got the connection for. Launchers hand out
  connections with as little as a minute left, and on a loaded Mac a
  plugin can take longer than that to use one, so quick requests (listing
  VMs, opening the event stream) failed in bursts, and nothing was logged.
  Now a connection made while its session was valid finishes what it was
  opened for (capped at 5 minutes), new handshakes need a live session,
  revocation still closes at once, and flintvmd logs every connection it
  closes without an answer and why (and any panic). Launchers renew
  sessions 5 minutes before they expire; the handshake allows 30 s instead
  of 5 s.
- **Upgrades no longer leave plugin services on the previous flintvm.**
  - `flintvm daemon start`/`restart` restarts plugin services whose
    launcher doesn't match the flintvmd it brought up; `flintvm plugin
    restart --stale` does it on demand, and `install.sh` runs it (and says
    when flintvmd itself is still the old version).
  - A launcher notices its `flintvm` binary being replaced (an upgrade) and
    exits with 75 so launchd starts the new one.
  - A flintvmd client's launcher proves its daemon link every 30 s with a
    real request; three failures in a row while flintvmd answers make it
    exit non-zero so launchd restarts it.
- **`plugin status` says whether flintvmd really works for a service**:
  "works (a request answered 12s ago)" instead of "connected" when a
  connection was merely handed out, `failing` with the error, each
  service's launcher version and flintvmd's, and "launcher older than
  flintvmd" with the fix.

## [0.3.5] - 2026-12-15

### Fixed

- **No Keychain dialogs in normal use, and nothing waits on one.** After an
  upgrade, `flintvm plugin status` hung on a Keychain dialog (release
  binaries were ad-hoc signed, so every build was a new app to Keychain
  access lists), and a plugin service reading a credential could block
  invisibly on one at login. Now:
  - `plugin status` (and `doctor`, `rm`, the broker's delete) never show a
    value and never prompt: they check items non-interactively;
  - every Keychain read is non-interactive: an item flintvm may not read
    fails at once with `keychain_needs_approval`; a service stops with
    `needs-approval` and a logged fix, and `status` says `credential needs
    approval`;
  - new `flintvm plugin approve NAME [--signing]`: once, in Terminal, at
    most one dialog per item; each is stored again as an item this flintvm
    owns (service `org.flintvm.plugin.v2`, signing keys
    `org.flintvm.plugin-signing.v2`; the 0.3.4 services are read as a
    fallback), and services waiting on it restart; the older copy is
    removed, or emptied;
  - deleting an item a different release created (macOS lets only the
    creating build delete it) overwrites its value instead: the secret is
    gone, it reads as missing, and a later write reuses it.
  - `plugin index show FILE` checks the built-in index key before your own.

### Changed

- **Releases are signed with a Developer ID** (hardened runtime, secure
  timestamp, fixed identifiers `org.flintvm.<name>`): `scripts/release.sh`
  signs `flintvm`, `flintvmd`, `flintvm-vmm` (with the hypervisor
  entitlement), `mke2fs` and `debugfs` with this Mac's Developer ID
  Application identity (`--sign-identity` to choose, `--adhoc` for local
  test builds only). Keychain items stay readable across upgrades.

## [0.3.4] - 2026-12-15

### Fixed

- **The CLI no longer takes over another store's daemon socket.** When
  nothing answered at a `--socket`/`FLINTVM_SOCKET` path, `flintvm` deleted
  the socket file and started a flintvmd there with the *default* data dir,
  so a host's socket got a daemon without its VMs, two daemons shared
  `~/.flintvm/state.db`, and the host's own launchd job then failed with
  "already listening". Now the CLI starts a daemon (and clears a stale
  socket) only for the store it owns (`<data dir>/flintvmd.sock`), passing
  `--data-dir` when `FLINTVM_DATA_DIR` is set; any other socket fails with
  `error[daemon_unavailable]: no flintvmd is answering at SOCKET`. A socket
  file is removed only when connecting is refused, never on a timeout or
  other error (flintvmd's own startup follows the same rule), and liveness
  probes time out after 10 s instead of hanging on a stuck daemon.
- **`flintvm daemon stop`/`restart` never signal another store's daemon.**
  When a daemon did not exit within 5 s, the CLI SIGTERMed the pid in the
  *default* store's `flintvmd.pid`, whatever socket it was stopping; that
  file can name another daemon or a reused pid. It now signals only the pid
  the daemon on that socket reported. `daemon start` only asks launchd to
  (re)start `com.flintvm.flintvmd` when that agent serves the same socket,
  and `daemon install` refuses a non-default store.
- **Tests never reach the real login Keychain.** On a Mac, one plugin
  signing test ran `flintvm plugin sign` against the login Keychain (where
  a publisher's real signing keys live) and blocked on its dialog. Test
  builds now honour `FLINTVM_PLUGIN_TEST_NO_KEYCHAIN=1`, which every plugin
  test sets: without a test store they behave as if there were no Keychain.
  `tests/plugin-sign-mac.sh`, which needs the real Keychain, only runs with
  `FLINTVM_PLUGIN_TEST_REAL_KEYCHAIN=1`.

## [0.3.3] - 2026-12-15

### Added

- **Install plugins by name.** `flintvm plugin install NAME` looks the name
  up in the flintvm index (`https://flint.hatchway.run/plugins/index.toml`),
  verified with an index key compiled into flintvm, with the same signature,
  expiry and rollback checks as before; the plan says "from the flintvm
  index (flint.hatchway.run)". `flintvm plugin search [QUERY]` and `flintvm
  plugin index show` (no file) list the live index. Unreachable, expired and
  rolled-back indexes fail with clear errors. `FLINTVM_PLUGIN_INDEX` /
  `FLINTVM_PLUGIN_INDEX_KEY` still override it (private and test indexes).
  Release builds refuse to ship without the real index key.

## [0.3.2] - 2026-12-15

### Added

- **Plugin host ports.** A plugin manifest may declare `[flintvmd] host_ports
  = [11435]`: its boxes can open TCP connections to the Mac's
  `127.0.0.1:11435` as `10.0.2.2:11435`, on top of their egress preset, and
  nothing else on the host. Enforced in the userspace gateway (new policy
  item `host:PORT`, e.g. `dev,host:11435`); local VMs are unchanged. The plan
  shows "boxes can reach host port N on this Mac" and a new or changed port
  asks for consent again; boxes and snapshots carrying a port an upgrade
  dropped are refused at start and fork. Additive: schema stays 1 (set
  `min_flintvm = "0.3.2"` when using it).

### Fixed

- **Guest processes no longer inherit the agent's file descriptors.**
  Commands started by `exec` (pipes and PTY), `exec -d`, a `run -d`
  service and `--on-fork` hooks saw extra fds (3 and 4, the agent's reaper
  wake pipe), which pushed a later pipe high enough that dash could not
  redirect it ("Bad fd number"). Every agent descriptor is now created
  close-on-exec, and each child marks everything above stderr close-on-exec
  before it execs (`close_range`, else /proc/self/fd), so a process gets
  only 0, 1 and 2. Needs a new agent: `flintvm pull IMAGE --refresh`.

## [0.3.1] - 2026-12-15

### Added

- **Grow VM disks at create.** `flintvm run --disk 20g` (also `workspace
  create --disk`; `disk_gib` on `POST /v1/vms` and workspaces) extends the
  VM's disk clone (sparse) and the guest agent grows the root ext4 online at
  boot (`EXT4_IOC_RESIZE_FS`; new agent feature `grow-root`, `pong` reports
  `root_bytes`). Shrinking is refused; snapshots and forks keep the size (a
  different `fork --disk` is refused); an image whose agent predates the
  feature is refused with a rebuild hint instead of booting a small disk.
  Plugin manifests may declare `[flintvmd] max_disk_gib` and
  `[flintvmd.defaults] disk_gib`; the scoped daemon applies the default and
  enforces the cap, and the plan shows "disks up to N GiB each". Additive:
  schema stays 1 (set `min_flintvm = "0.3.1"` when using them).

- **Plugin publishing without a key step.** `flintvm plugin sign MANIFEST`
  creates an Ed25519 minisign key for the manifest's publisher ID the first
  time (secret only in the login Keychain, service
  `org.flintvm.plugin-signing`) and reuses it after; it writes the public
  key (key ID as a comment) into `[publisher]`, signs the exact final bytes,
  verifies them the way `install` does, and writes `MANIFEST.minisig`.
  `--print-public-key` prints the public half; `--export-secret-key FILE`
  (0600, loud) is the explicit offline backup. `flintvm plugin index add
  NAME URL` verifies the manifest at URL and adds or updates its entry
  (`min_release` from it), bumps version and expiry and signs with the index
  key (made the same way); also `index show FILE` and `index key`. CI and
  Linux use `FLINTVM_SIGNING_KEY` or `--key-file` (0600); no key file is
  ever created implicitly. `scripts/plugin-sign.sh` keeps only test helpers.

## [0.3.0] - 2026-12-15

### Changed

- The `flint.owner` label and names starting with `plugin.` are reserved
  for plugin namespaces. On the main API, create, fork, snapshot and image
  import refuse the label; create, fork (including `name_prefix`), workspace
  create/fork and image import refuse the names (400). Nothing else about
  the main API changed.

### Added

- **Plugins, milestone 4 (end-to-end Mac).** `flintvm plugin status` and
  `flintvm doctor` report each job's last report and its age, the program's
  channel, its flintvmd link and live sessions (`GET /v1/plugins/sessions`),
  the last failed upgrade, pending revokes, and one actionable next step.
  Plugin logs rotate at 1 MiB keeping 3 old files, with lines over 16 KiB
  cut (redaction can't be split by the cut). An upgrade that fails anywhere
  after the old release stops (config, image registration, readiness) rolls
  back by itself without asking again. `plugin rm` with the publisher's hub
  unreachable removes everything local and keeps a pending revoke (only the
  login program's Keychain items and a verified copy of its revoke program),
  retried by reconcile at login and every 15 minutes; `rm NAME
  --abandon-revoke` gives up. A plugin's flintvmd client waits for flintvmd
  instead of crash-looping, and carries on across flintvmd restarts. `rm`
  also deletes the plugin's registered guest images. New `flintvm plugin
  restart NAME`. `tests/plugin-acceptance-mac.sh` runs a real plugin
  (hatchway) end to end on a Mac.
- **Cross-store import.** `flintvm plugin adopt NAME --from-data-dir DIR
  VM...` (`POST /v1/vms/import`) moves stopped VMs from another flint 0.1 or
  flintvm 0.2 data directory, such as a `hatchway hosts connect` host's
  private store, into flintvmd: disks, snapshots, image bases and kernels,
  paths rewritten, owner-stamped, atomic per VM; the source rows are marked
  moved.
- **Plugins, milestone 3 (scoped daemon).** flintvmd serves a restricted,
  capability-gated listener (`flintvmd-plugins.sock`) and the plugin channel
  answers `{"op":"daemon"}` with a pre-authenticated connection to it
  (`SCM_RIGHTS`), for the manifest's `[flintvmd].service` only. Each
  installation gets an owner-stamped namespace (VMs, snapshots, images);
  foreign objects are indistinguishable from missing ones. Only declared
  operations, events, guest ports and egress presets; no host mounts or
  paths, no raw agent port, loopback forwards only; daemon-enforced
  VM/CPU/memory quotas; mediated guest TCP (`/tcp?port=22`); owner-filtered
  events. Install and upgrade register the plugin's guest images by digest;
  `rm`, `auth logout` and upgrade revoke daemon sessions and close their
  streams; `rm` lists the VMs left behind. New `flintvm plugin adopt NAME
  VM...`. Main socket: `POST /v1/plugins/sessions`, `DELETE
  /v1/plugins/{installation}/sessions`, `POST /v1/plugins/images`, `POST
  /v1/plugins/{installation}/adopt`.
- **Plugins, milestone 2 (local lifecycle).** `flintvm plugin install` now
  installs: after consent (an interactive prompt, or `--accept-plan-digest`
  with a portable digest of the signed manifest, key and `--set` values) it
  stages the release, runs the publisher's login program once over a framed
  channel (browser approval, secrets straight to the login Keychain), writes
  config and one LaunchAgent per service, and starts the services through
  `flintvm plugin launch`, which re-verifies the program's SHA-256 and gives
  it a clean environment plus one channel (`FLINTVM_PLUGIN_FD`) for brokered
  `get`/`put`/`delete` and health `report`s. Installs are journaled under a
  lock and resume after a crash at any step with the same installation (one
  remote record). New: `plugin status`, `logs` (redacted), `auth
  login|status|logout`, `upgrade [--plan]` (consent only for new grants,
  rollback on a failed health check), `rm [--purge]` (revokes, deletes
  Keychain items and plists) and `reconcile` (run at login). The channel
  matches hatchway's plugin contract.
- **Plugins, milestone 1 (contract and dry run).** `flintvm plugin install
  NAME|URL --plan` fetches a publisher's minisign-signed TOML manifest over
  HTTPS, verifies the signature before reading any field, validates it against
  the strict manifest v1 schema (unknown fields, unsafe paths, reserved env
  keys, invisible characters, `full` egress and raw agent ports are refused
  with the offending field named), checks `min_flintvm`, plugin API, platform,
  downgrade and replay, downloads and verifies every pinned artifact (size,
  SHA-256, arm64 Mach-O / ext4) into a temporary directory, and prints the
  computed plan: files, LaunchAgents, argv/env, network destinations, VM limits,
  Keychain items and what the plugin can never do. `--json` prints the plan
  and its digest. Short names resolve through a signed, expiring index
  (`FLINTVM_PLUGIN_INDEX`; no public index yet). Nothing is executed or
  installed; without `--plan` the consent summary is shown and the command
  exited with `error[install_unavailable]` in milestone 1. See [docs/plugins.md](docs/plugins.md).
- New crate `crates/flintvm-plugin`; publisher tooling `scripts/plugin-sign.sh`
  (keygen, sign, verify, hash, check, throwaway TLS) and
  `scripts/plugin-serve.sh` (serve the fixture plugins over loopback HTTPS with
  keys and certificates generated per run; no private keys are committed).
- CLI errors with a stable code print as `error[CODE]:`; with `--json` they are
  `{"error","code","hint"}` on stderr.

## [0.2.0] - 2026-12-14

### Renamed to flintvm

flint is now **flintvm**. Nothing about how VMs run changes; the names do:

| 0.1 | 0.2 |
|---|---|
| `flint` | `flintvm` |
| `flintd` | `flintvmd` |
| `flint-vmm` | `flintvm-vmm` |
| `~/.flint/` (install prefix and data) | `~/.flintvm/` |
| `share/flint/` | `share/flintvm/` |
| `~/.flint/flintd.sock` | `~/.flintvm/flintvmd.sock` |
| `flint-VERSION-darwin-arm64.tar.gz` | `flintvm-VERSION-darwin-arm64.tar.gz` |
| `FLINT_*` environment variables | `FLINTVM_*` |
| launchd job `com.flint.flintd` | `com.flintvm.flintvmd` |
| MCP server name `flint` | `flintvm` |

Kept as they are, so existing images, snapshots and integrations keep working:
the guest agent `flint-agent` (`/sbin/flint-agent`), guest paths such as
`/run/flint/…` and `/run/secrets`, the vsock protocol, the `flint.*` label
keys, the HTTP API (`/v1`) and the install URL
(`https://flint.hatchway.run/install.sh`). The post-restore hook gets
`FLINTVM_FORK_INDEX`, `FLINTVM_VM_NAME` and `FLINTVM_PARENT` and, until 0.3.0,
the same values under their `FLINT_*` names.

### Migrating from 0.1

- **Your data moves by itself.** Re-run the installer (or run any `flintvm`
  command). If `~/.flintvm` has no state yet and `~/.flint` does, flintvm stops
  the old `flintd`, moves VMs, snapshots, workspaces, images, kernels, logs,
  `state.db` and `config.json` to `~/.flintvm`, rewrites the absolute paths
  stored in the database, snapshot manifests and image metadata, and leaves
  `~/.flint/MOVED_TO_FLINTVM`. The move is a rename on the same volume, so it
  takes well under a second even with large images.
- **Stop running VMs first.** If the old daemon still has running or paused
  VMs, nothing moves and flintvm says so; run `flint stop --all`, then any
  flintvm command.
- **PATH.** The installer rewrites the `~/.flint/bin` PATH line it added before
  to `~/.flintvm/bin` in place (zsh, bash and fish). Open a new terminal.
- **Old names keep working until 0.3.0.** `flint` prints
  `flint is now flintvm; use flintvm …` on stderr and runs `flintvm`;
  `flintd` and `flint-vmm` are symlinks to the new binaries, and
  `~/.flint/bin/{flint,flintd,flint-vmm}` point at them too. `FLINT_*`
  environment variables are read when the `FLINTVM_*` one is not set, with a
  one-time note on stderr. The installer still honours `FLINT_DIST_URL` and the
  other `FLINT_*` settings.
- **launchd.** If `flint daemon install` was used, the `com.flint.flintd` job is
  replaced by `com.flintvm.flintvmd` during the move.
- **Clean up.** `flintvm doctor` reports a leftover `~/.flint`; once no shell or
  integration uses `~/.flint/bin`, remove it with `rm -rf ~/.flint`.

### Added

- **Post-restore hooks and env overrides.** `flintvm snapshot`, `flintvm fork` and
  `flintvm workspace fork` accept `--on-fork CMD` and repeatable `--env K=V`.
  `snapshot` records defaults for later forks; fork flags override them per
  clone. The guest agent runs `/bin/sh -c CMD` in each clone after the RNG
  reseed and `/run/flint/env` write, before replying `synced`/reporting ready,
  with `FLINTVM_FORK_INDEX`, `FLINTVM_VM_NAME` and `FLINTVM_PARENT` plus image
  defaults/secrets/overrides. A non-zero hook fails the restore/fork closed.
  `--env` overrides are written to `/run/flint/env` and merged into later exec
  defaults. The agent advertises `on-fork`/`fork-env`; old images get a clear
  `flintvm pull IMAGE --refresh` hint.
- **`flintvm exec -d/--detach`** starts a process detached (`setsid`, stdin
  `/dev/null`, stdout/stderr to the VM console log) and prints its PID. Added
  the additive agent `spawn` op / `spawned` event (`exec-detach` feature) and
  `ExecRequest.detach` (`POST /v1/vms/{key}/exec` returns `{"pid":N}`).
- **Exec stdin streaming and docker-like exit semantics.** `flintvm exec` (and
  `flintvm run` with piped stdin) now streams stdin as an HTTP chunked request
  body instead of reading it to EOF first, preserving EOF/half-close semantics.
  The agent drains output already buffered when the main child exits and
  returns immediately without waiting for inherited stdio; flintvmd aborts an
  open stdin body pump when the command exits, so background children holding
  stdio cannot hang the CLI.
- **Reliable `flintvm connect`.** Upgraded streams preserve bytes buffered with
  the HTTP 101 response, stdin EOF half-closes the write side while replies
  continue, and the VMM vsock muxer preserves pipelined `CONNECT` bytes,
  supports virtio-vsock half-close (`OP_SHUTDOWN` flags), and drops stale
  LocalInit connections when the host disappears. Covered by 50 sequential +
  10 concurrent echo sessions.
- **Post-restore RNG reseed is confirmed; old images fall back to VMGenID-only
  with a warning.** The guest agent now forces an immediate CRNG reseed
  (`RNDADDENTROPY` + `RNDRESEEDCRNG`) and only replies `synced` on success, and
  listens on vsock port 9000 for the VMM's 37-byte VMID entropy push
  (acknowledged with `OK`). VMGenID's fresh 16-byte generation ID and edge
  interrupt remain the pre-resume in-kernel reseed. Restored/forked VMs report
  `rng_reseed: "confirmed"` in inspect/JSON. Images with an older agent lack
  `rng-reseed`: measured 20 repetitions × 8 clones gave 16/16 unique
  `getrandom` + `/dev/urandom` outputs every rep from VMGenID alone, so they
  are allowed by default with a one-line warning and
  `rng_reseed: "vmgenid-only"`; `FLINTVM_STRICT_RESEED=1` / config
  `strict_reseed` keeps the previous fail-closed behavior (`flintvm pull IMAGE
  --refresh` hint). Requested `--on-fork`/`--env` features still fail closed
  when missing, and fail only when actually requested. Documented in
  `SECURITY.md`.

- **Named networks: VM-to-VM by name.** `flintvm network create NAME` / `ls` /
  `rm` manage private `10.89.N.0/24` overlay networks; `run`, `fork`,
  `workspace create` and `workspace fork` accept `--network NAME` and repeatable
  `--alias NAME` (plus additive API fields `network`/`aliases` on create/fork
  requests and `network`/`network_ip`/`aliases` on `VmInfo`). Running members
  resolve each other by VM name or alias through the existing userspace DNS
  (`10.0.2.3`); the VM's own name resolves to `127.0.0.1`. TCP goes directly
  between VMMs over a per-member `peer.sock` (unix stream, peer overlay IP/port
  preserved) and UDP over `udp.sock` (framed unix datagrams, ≤1472-byte payload);
  flintvmd owns the address plan and pushes live membership over the additive
  `net_directory` VMM control op. No sudo, no new daemon/helper, no flintvmd data
  path. Different networks and network-less VMs stay isolated (all non-directory
  `10.89.0.0/16` traffic is refused before egress policy). Same-network peers
  are allowed even under `--net none --network NAME`/allowlists (documented as
  a trust group); all other egress still obeys `--net`. Plain `--net none`
  without `--network` keeps the stronger old behavior: **no network device at
  all** (only loopback); `--net none --network NAME` is the case that gets a
  userspace NIC with policy `none` for peer-only traffic. Forks/restores
  inherit the network and get their own name/overlay IP and fresh gateway stack
  while the guest keeps its private `10.0.2.15/24`, so a clone never wakes with
  the parent's overlay identity or needs guest network reconfiguration. Docs:
  `docs/NETWORKING.md` (architecture,
  isolation, egress semantics, measured M1 throughput/latency),
  `docs/SECURITY.md`, `SECURITY.md`, `docs/CLI.md`; tests:
  `crates/flint-net/tests/overlay.rs`, `tests/net-vm-e2e.sh` (postgres +
  `psql -h db`, isolation, 2 forks, workspace, perf).
- **Reaching one VM from another via the host (works today):** documented in
  `docs/NETWORKING.md` — publish a guest port with `-p HOST:GUEST` and dial
  `10.0.2.2:<HOST>` from any other VM, with the port namespace, egress-policy
  and security caveats spelled out.

### Fixed

- `fork --name-prefix` no longer fails with "a VM named … already exists" when a generated name collides; it retries like unprefixed names.
- `flintvm connect` no longer discards bytes that arrive together with the HTTP
  upgrade response (`ShellSession` now retains the reader buffer), and
  sequential/concurrent connections no longer lose pipelined data or tear down
  half-closed streams.
- `flintvm exec` no longer buffers piped stdin until EOF, returns promptly when
  a child leaves a background process holding stdout/stderr, and no longer
  joins a writer blocked on an open client stdin after the command exits.
- Fork/restore clones no longer warn that the vmid reseed listener never
  answered: the agent now actually binds the reseed port and acks only after
  reseeding, and flintvmd's `sync` forces an immediate `RNDRESEEDCRNG`.
- The VMM vsock muxer no longer resets the whole stream on host EOF (breaking
  half-closed clients), no longer leaks stale LocalInit connections, and no
  longer drops bytes pipelined after `CONNECT <port>`.

### Tests

- Agent Linux tests for streaming stdin before EOF, background-child exit with
  buffered output, 50 sequential + 10 concurrent `tcp_connect` echo sessions,
  post-restore hook env/failure, and VMID/reseed framing. Client upgrade-buffer
  test. CLI tests for streaming stdin, open-stdin exit, `exec -d`, 50+10
  connect echo, and snapshot/fork `--on-fork`/`--env` (fake backend). New
  real-HVF e2e steps cover each field report including 20 repetitions of
  8-clone `/dev/urandom` + `getrandom` divergence. Old-agent VMGenID-only
  divergence was measured separately on the M1 (20 × 8 clones, 16/16 unique
  every rep).

- **`flintvm run -d IMAGE` runs the image's ENTRYPOINT + CMD as a supervised main
  service, like `docker run -d`.** The guest agent (PID 1) starts and supervises
  the process; output goes to the guest console (`flintvm logs`); `flintvm inspect`
  reports `service: running` / `service: exited(CODE)` and its exit code/restart
  count. The OCI `Entrypoint`, `Cmd`, `Env`, `WorkingDir`, `User` (name or
  `uid:gid` via `/etc/passwd`/`/etc/group`) and `StopSignal` are honoured;
  `ExposedPorts` prints a `--publish` hint when not mapped. Trailing args
  replace CMD (keeping ENTRYPOINT), `--entrypoint CMD` replaces ENTRYPOINT,
  `--restart no|on-failure|always` supervises restarts (default `no`), and
  `--no-cmd` boots an exec-driven VM with no service. Single-shell image CMDs
  (`/bin/sh`, `bash`, …; alpine/ubuntu/agent) are treated as "no service" for
  `-d`; foreground `flintvm run` is unchanged and `flintvm build`/workspace VMs never
  start a service. Snapshots/forks restore a running service and its supervision
  state; images with an older guest agent fail with a `flintvm pull IMAGE
  --refresh` hint. Additive agent ops `service_start` / `service_status` and a
  `"service"` entry in `AGENT_FEATURES`. E2E covers Postgres + psql, fork of a
  running Postgres, override args/`--entrypoint`, `--no-cmd`, non-root User,
  nginx `--publish`+curl, the ExposedPorts hint and `--restart on-failure`.
- **Idle auto-pause for every VM, not just workspaces.** `flintvm run --idle SECS`
  and `flintvm fork --idle SECS` (plus `workspace fork --idle`) set a per-VM
  timeout (`0`/`off` disables; `30s`/`30m`/`1h` accepted); forks inherit the
  snapshot/source timeout unless overridden. The existing daemon-wide
  `FLINTVM_IDLE_PAUSE_SECS` / `idle_pause_secs` config now applies to all VMs with
  no per-VM setting, and remains **off (0) by default** because `run -d`
  services look idle while waiting for requests. `--idle 0` opts out even with
  a global default.
- **Idle definition and transparent wake.** A VM is idle only with no in-flight
  guest operation (exec/shell/connect/cp/files/workspace ops/MCP), no followed
  console (`logs -f`, PTY/shell), no active port-forward client
  connection, guest CPU below 5% of one core (sampled from the VMM process), and
  no guest network bytes/open connections (additive VMM control `stats` op).
  Idle-paused VMs show `paused (idle)` in `ls`/`inspect` (JSON `paused_reason:
  "idle"`, plus persisted `idle_secs`), emit `vm.state` with message `paused
  (idle)`, and resume transparently on exec, shell, `logs -f`, connect,
  file access, port-forward connection, workspace ops, MCP calls and API guest
  requests, emitting `vm.ready` with `resumed (idle)`.
- **Pause semantics:** idle pause is a VMM vCPU park (no snapshot), so fork
  copy-on-write memory and agent-held secrets are untouched; the fail-closed
  pre-snapshot secret scrub is unchanged for snapshots/warm stops. VMM control
  `{"op":"stats"}` exposes userspace-net byte/connection counters.
- **Snapshots, forks and warm stops now support 3- and 4-vCPU VMs** (up from 2).
  5+ vCPUs are refused with a clear error that names the 4-vCPU limit. Multi-vCPU
  capture/restore keeps one `VcpuCheckpoint` per core (including an `offline`
  marker for cores parked in PSCI CPU_OFF), restores all GIC redistributors and
  per-vCPU ICC/vtimer state, re-applies device IRQ lines, and forces the vtimer
  unmasked so idle secondary cores cannot restore with a dead timer. Workspaces
  can be created with `--cpus` up to 4, and the MCP schema allows 4 vCPUs.

### Ports, forks and API hardening

- **Forks can publish ports.** `flintvm fork SNAP -p/--publish [ADDR:]HOST:GUEST`
  and `flintvm workspace fork --publish` assign forwards to clones (API
  `ForkRequest.ports` / `WorkspaceForkRequest.ports`; previously silently
  ignored). `HOST+:GUEST` (e.g. `8081+:3000`) increments the host port per
  clone (`clone i = host + i`); the whole fork fails up front if any clone port
  duplicates or is already taken (another VM or a host listener), and the fork
  output prints the PORTS mapping per clone. Forks without `--publish` still
  start with no forwards.
- **Live port changes.** `flintvm port add VM [ADDR:]HOST:GUEST`, `flintvm port rm
  VM HOST`, `flintvm port ls VM` plus `GET/POST /v1/vms/{key}/ports` and `DELETE
  /v1/vms/{key}/ports/{host}` add/remove forwarders on running (or paused)
  VMs immediately and persist them for stopped VMs; daemon-managed via the
  existing agent `tcp_connect` path (no new VMM control op; documented in
  `docs/PROTOCOL.md`).
- **Bind address.** `--publish`/`-p` accepts `[ADDR:]HOST:GUEST`, defaulting
  to `127.0.0.1`; binding a non-loopback address prints a one-line warning and
  is stored as `ports[].bind` in JSON/inspect.
- **Lineage in `ls`.** `flintvm ls` gained a `FROM` column (`snap:<snapshot>` /
  `ws:<workspace>`) and `--tree` to nest forks under their source VM; `VmInfo`
  JSON carries `lineage`.
- **Strict request bodies.** API request types use `deny_unknown_fields` and a
  custom JSON extractor that also validates nested objects for shared types:
  unknown fields in requests return HTTP 400 with the field name. Shared
  response/request types (`PortMapping`, `Volume`, `WorkspaceMount`,
  `ImageConfigInfo`) remain lenient on deserialize so clients can read
  responses from a newer daemon. The hatchway driver (`vmd-flint`) sends only
  known fields, so no compatibility exceptions were needed.
- **Papercuts.** `flintvm rm` reports snapshots removed with a VM (`removed N
  snapshot(s): a, b`), `flintvm snapshots rm` on a missing name hints that
  snapshots go with their VM, and removing a running VM hints the exact force
  command with its resolved name (`flintvm rm -f web-test`).
- **Tests.** Fake-backend unit tests cover fork port expansion/conflict refusal,
  workspace fork ports/lineage, live add/list/remove/bind, lineage, snapshots/
  running-rm hints, strict 400s (including nested fields and hatchway's create
  body), and CLI output/warnings; macOS e2e adds fork `--publish` N clones
  (curl each + conflict refusal + lineage), live `port add/rm`, and unknown
  field 400.

### Performance

- **Named-network VM-to-VM performance (M1, 2 vCPU/512 MiB Alpine VMs, release):**
  TCP round-trip latency median 0.102–0.141 ms (p95 0.16–0.18 ms, 2000 round
  trips, 3 runs; earlier same-code set 0.133–0.163 ms); 64 MiB one-way TCP
  throughput 199.9–203.0 MiB/s (median 200.4; earlier set 174–191 MiB/s);
  `psql -h db` query round trip median 0.233 ms (earlier set 0.186 ms).
  Conditions and method are in `docs/NETWORKING.md`; measured on the shared
  testbed with `bench/netprobe.rs`. Host AF_UNIX default buffers on macOS are 8 KiB per
  direction, which capped the same path at ~18 MiB/s; peer sockets are widened
  to 1 MiB and TCP socket buffers raised from 64 KiB to 128 KiB per direction.
- **Cold-cache snapshot restore: 49–53 ms → 25–34 ms p50 with snapshot files
  evicted** (rootless `msync(MS_INVALIDATE)` method, `mincore`-verified; see
  `docs/benchmarks.md`). Restore maps the sparse `memory.bin` `MAP_PRIVATE` and previously paid one
  random disk read per touched 16 KiB page after the vCPUs resumed. On restore,
  `crates/vmm/src/memory_prefetch.rs` now discovers the file's allocated extents
  with `SEEK_DATA`/`SEEK_HOLE` (holes/zero pages are never read), warms them via
  parallel `madvise(MADV_WILLNEED)` over a temporary read-only mapping
  overlapped with VM/GIC/device setup, and unmaps that mapping before vCPUs run
  so clone `phys_footprint` (~6 MiB) and copy-on-write fork sharing are
  unchanged. A cheap `mincore` sample skips all prefetch work on a warm cache.
  No snapshot format change: existing `ignition-snapshot-v3` snapshots work,
  dense files and filesystems without hole reporting fall back to whole-file
  prefetch, and any error is non-fatal.
  Measured on the M1 Pro (n=20 warm + n=20 cold per config, baseline VMM
  `9722d1ea141f8089` → prefetch `ba955c3aa339995e`; 512 MiB / 2 GiB, 1–4 vCPU):
  snapshot-files-evicted cold p50 49–53 ms → **25–34 ms** (**44–48 %** faster
  at 512 MiB, **31–41 %** at 2 GiB), while warm p50 stays 17.5–19.0 ms. Fork-8
  cold wall p50 55–59 ms → **37–43 ms**; all clones pinged and per-clone
  footprint stayed ~6 MiB. These numbers were measured with idle foreign VMMs
  present; not gate-quality (no zero-foreign window was available on the
  shared M1). The older 0.2–1.2 s soak-warmup/first-restore figure was not
  re-measured with prefetch and is kept only as a historical caveat.
- **Cold-cache restore benchmark** (`bench/bench.py coldrestore`): rootless
  cold cache via `msync(MS_INVALIDATE)` on each snapshot file (verified with
  `mincore`: 0 resident pages, no sudo/copy), warm+cold p50/p95 at 1/2/4 vCPU
  and configurable RAM, and cold fork-8 fan-out, plus cold-restore breakdown
  fields in `Restore-breakdown` (`prefetch`).
- **4-vCPU snapshot/restore/fork measurements** on the merged code: cold boot
  p50 174.3 ms, warm restore p50 18.5 ms (n=50), fork-8 wall median 35.3 ms at
  4 vCPU / 512 MiB; 30 busy + 30 idle snapshot→restore→fork cycles at 4 vCPU
  after the merge (and 30 each at 1/2/3/4 vCPU before it) all passed
  (`docs/benchmarks.md`).

### Fixed

- **PSCI CPU_OFF / CPU_ON on secondary vCPUs.** CPU_OFF previously returned
  `NOT_SUPPORTED`, which made Linux BUG in `cpu_die()`; offline cores are now
  parked (still participating in snapshot/pause rendezvous) and restored
  offline, and a later CPU_ON resets the core to its architectural reset state
  with the shared CNTVCT offset before starting it. PSCI AFFINITY_INFO reports
  ON/OFF so hotplug does not wait for a timeout.
- **Secondary-core vtimer restore.** Restored vCPUs are unmasked even if the
  snapshot captured `vtimer_mask=true` mid timer activation, matching the reset
  path and preventing a wedged timer/RCU stall on idle cores.
- **Snapshot/fork error text** no longer mentions a stale version number.

### Tests

- 8 unit tests in `crates/vmm/src/memory_prefetch.rs` for extent discovery,
  hole skipping, chunk/worker planning, asynchronous prefetch, warm-cache skip
  and non-fatal no-op paths; `cargo test -p flintvm-vmm` 77/77 passed and
  `tests/e2e-mac.sh` 36/36 passed (after merging main, including the 4-vCPU
  workspace warm-stop/fork/diff/pull step added by lane/vmm).
- Service supervision tests: `crates/flint-agent` 48/48 (service lifecycle
  running/exited status, `on-failure` restart, default SIGTERM stop, StopSignal
  parsing, env parsing); `cargo test -p flintd -p flintvm -p flint-client` passed
  (52+16+11+9+4 tests) plus `flint-proto`, `flint-api`, `flint-image`; real-HVF
  `tests/e2e-mac.sh` **49/49 passed** on the M1 Pro (merged with `lane/cli`) with the new `run -d`
  service steps (Postgres+psql, fork of running Postgres, override args,
  `--entrypoint`, `--no-cmd`, non-root User + WorkingDir, nginx
  `--publish`+curl, ExposedPorts hint, on-failure restart, stop/start cold
  service restart).

## [0.1.3] - 2026-12-14

**Snapshots, forks and warm stops of VMs with secrets now fail closed unless
secret removal is confirmed.**

### Security and secrets

- **Fail-closed secret scrubbing.** Before any snapshot, fork (which snapshots
  first) or workspace warm stop, `flintd` clears the agent's managed secrets
  and `/run/secrets`, then confirms via the additive `secrets_status` agent op
  that both are empty. If the clear fails, the agent is unreachable,
  `secrets_status` is unsupported, or entries remain, the operation is refused
  with a `secrets_not_cleared` error and the live VM keeps its secrets.
  `--allow-secrets-in-snapshot` on `flint snapshot`, `flint workspace stop` or
  `flint workspace fork` overrides the refusal, logs a warning and emits a
  `snapshot.warning` event; treat such snapshots as secret-bearing. The
  scrubbing still removes only the agent's managed references — copies already
  held by running processes (env/argv/heap/children), files written elsewhere,
  and freed bytes in guest RAM are not zeroed, and snapshots are plaintext at
  rest.
  **Images built before 0.1.3 must be rebuilt to snapshot secret-bearing
  workspaces:** run `flint pull IMAGE --refresh` for pulled images, re-run
  `flint build` (or `flint pull agent --refresh`) for built-in/`agent` images,
  and re-import any imported disk with a current agent; older agents do not
  support `secrets_status`, so the operation fails closed with a hint.
- **E2E coverage** for the fail-closed clear/confirmation path (e2e is now 33
  steps).

### Compliance and attribution

- **Release automation now always ships the GPL corresponding source.**
  `scripts/release.sh` builds/verifies the Linux kernel source bundle,
  metadata/written-offer bundle, and the e2fsprogs source tarball + notice,
  refuses to produce a release if any corresponding-source artifact is missing
  or fails its checksum, stages them next to the binary tarball in `dist/`, and
  prints an upload command that includes every source asset. The tag release
  workflow builds and uploads the kernel source bundles and attaches them (plus
  e2fsprogs source) on every release, including when a Mac-built tarball is
  already attached. The self-hosted `dist/v<version>/` layout carries the same
  files; release notes are generated from
  `packaging/RELEASE_NOTES.template.md` and must link each source asset.
- **Kernel source bundles** now include `COPYING.linux` (GPL-2.0 text)
  alongside the upstream tarball, config and build scripts.
- **Stronger notices and headers.** `NOTICE` reproduces ignition's NOTICE and
  attributes AWS Firecracker/Amazon copyright, libkrun (HVF + virtio-fs),
  crosvm (BSD-3-Clause, full text in `third_party/licenses/`), rust-vmm,
  smoltcp, Linux and e2fsprogs; every Rust file under the ignition-derived VMM
  crates and the virtio-fs port carries a prominent modification notice; the
  guest kernel config carries its Firecracker derivation notice.
  `THIRD_PARTY.md` lists each bundled component with license and source, and
  `scripts/check-attribution.sh` gates CI/releases.
- **`flint licenses`** prints the bundled components, licenses and
  corresponding-source locations (`--json` supported).
- **Dependency license audit** (`docs/license-audit.md`,
  `third_party/dependency-licenses.tsv`, `about.toml`): 208 third-party crates
  across both workspaces, all under permissive/notice-preserving licenses
  (MIT, Apache-2.0 incl. LLVM exception, BSD-2/3, ISC, 0BSD, Zlib, BSL-1.0,
  Unlicense, CC0, Unicode-3.0, CDLA-Permissive-2.0; `fdt` MPL-2.0 is a
  dev-dependency only, not shipped); no GPL/AGPL dependency is linked.
  `flint-vmm-bin` now declares its license.

## [0.1.2] - 2026-12-14

First-run experience release: install, doctor, first boot and the first agent
workspace now work on a clean Mac without Homebrew.

### Changed

- **No Homebrew needed.** flint ships standalone arm64 `mke2fs` and `debugfs`
  (statically linked against everything but `libSystem`) plus `mke2fs.conf`,
  their notice and the GPL-2.0 e2fsprogs 1.47.3 corresponding source and
  reproducible build script in `share/flint/`. The image builder prefers the
  bundled tools over host installations, so `flint pull`, `flint run`,
  `flint build` and workspace creation no longer need `e2fsprogs` from
  Homebrew. `NOTICE` updated.
- **Installer PATH setup.** `install.sh` adds one idempotent `# flint` block to
  the shell startup file (`~/.zshrc`, `~/.bash_profile` or fish config) for the
  default `~/.flint` prefix and prints one pasteable command for the current
  terminal (`--no-modify-path` / `FLINT_NO_MODIFY_PATH=1` opt out). It also
  defaults to the self-hosted distribution (`FLINT_DIST_URL`, default
  `https://flint-build.hatchway.run/dist`, reading `latest` and
  `v<version>/<tarball>[.sha256]`; set `FLINT_DIST_URL=github` for GitHub
  releases).
- **Clearer doctor and first-run guidance.** `flint doctor` shows an empty
  image cache and an idle daemon as informational rows (`·`) instead of
  warnings, points at the bundled ext4 tools, and ends with a concrete next
  step; bare `flint` prints three getting-started examples instead of the full
  command list; `flint run` explains the first image pull; `flint workspace
  create` auto-pulls a missing image like `flint run` and prints how to open
  `/work`; zero-total progress phases show their description rather than a
  misleading 0% bar.
- **Agent build progress.** The one-time built-in `agent` image build
  announces its ~2–3 minute / ~3 GB cost up front and prints named step
  progress on stderr (e.g. `[4/15 · 5s] Installing Git, compilers, Python and
  Go`), using the daemon's serialized build so concurrent creates cannot build
  twice; cached builds report immediately.

### Fixed

- **Relative `--repo` paths and non-root checkouts.** The CLI resolves
  `--repo .`/relative paths against the client's working directory before
  calling the daemon (it could otherwise select the daemon's own directory) and
  validates that the path is a git checkout with a commit. The workspace repo
  tar is now created and extracted as the image user (writing to the guest
  user's private temp file and extracting with `-o`), so `--image agent` with
  its non-root `agent` user works instead of failing on `/root`; images without
  git get a clear hint to use `--image agent` instead of an `ENOENT`.
- **Image capacity and ext4 tool diagnostics.** Sparse disk capacity is labelled
  as logical, and invalid `mke2fs` override paths are diagnosed before
  `debugfs` runs.
- **Tests and docs.** Added `tests/ftue-mac.sh` (clean-home, PATH-without-
  Homebrew first-install journey through agent build, fork, diff and pull) and
  `docs/ftue-audit.md` (ranked audit with before/after transcripts); the
  getting-started quickstart now walks fork → diff → branch with copy-pasteable
  commands.

## [0.1.1] - 2026-12-14

First release. flint runs real ARM64 Linux microVMs on Apple silicon Macs:
Firecracker-style VMs on Hypervisor.framework with fast boots, millisecond
snapshot restores, copy-on-write forks, OCI images, userspace networking,
virtio-fs host mounts, and agent workspaces.

**Platform:** Apple silicon (M1 or newer) and macOS 15+. Built for trusted
workloads — there is no security boundary between guest and host yet.

### VMM, kernel, and guest agent

- **VMM (`flint-vmm`)** — own Hypervisor.framework ARM64 VMM with in-kernel
  GICv3, virtio-mmio block/net/vsock/rng/balloon, console, line-JSON control
  socket, seatbelt sandbox profile, and `--help`/`--version`. One VMM process
  per VM; `flintd` reads per-VM timing events.
- **Snapshots and forks** — full CPU/GIC/RAM/disk snapshots written atomically;
  restore maps guest RAM `MAP_PRIVATE` so clean pages are shared; parallel
  forks restore in staggered waves with per-clone hostname, MAC, clock and RNG
  reseed and one-operation restore sync; snapshot labels, fork name prefixes,
  all-or-nothing forks, prune. Snapshots and forks of VMs with more than 2
  vCPUs are refused by the CLI (the 4-vCPU restore soak passes).
- **Guest kernel** — pinned Linux **6.18.67-flint** (no modules): virtio-blk/
  net/vsock/rng/balloon/gpu/fs, cgroup v2, overlayfs, nftables NAT, so a plain
  `dockerd` starts inside a guest. Reproducible build pinned by `kernel.env`,
  with GPL-2.0 corresponding-source and metadata bundles.
- **Guest agent** — static aarch64-musl PID 1 on vsock 5252: mounts `/proc`,
  `/sys`, `/dev`, `/run`, `/tmp`, cgroups; configures hostname and networking
  from the kernel cmdline; exec (pipe/PTY, resize, signals), file read/write,
  `sync`, `configure`, `shutdown`; readiness push; capability handshake so old
  images fail fast with a rebuild hint; virtio-fs mount support; secrets
  mirrored into `/run/secrets`. `flint-agent --version` reports `0.1.1`.
- **Measured on an M1 Pro** (512 MiB guests, gated quiet-window run unless
  noted): cold boot p50 **122 ms** (1 vCPU) / **151 ms** (2 vCPU); restore →
  first agent reply **18.9 ms** p50 (19.9 p90, n=50); fork fan-out 1/8/16/32
  in **18.5/37/72/115 ms** (`flint fork -n 8` ~110–130 ms via the CLI);
  64 of 64 idle 512 MiB clones in **395.5 MiB** total (~6.1 MiB each), idle
  CPU 0.25% p50 / 1.4% max; snapshot **37–100 ms**; exec round trip 0.66 ms
  p50, ping 0.24 ms p50; warm `flint run alpine -- echo hi` p50 ~200 ms;
  500 boot + 500 restore soak and 200 + 4×16 4-vCPU restores with **0
  failures** (~1,800 VM lifecycles).

### Networking and egress policy

- **Userspace IPv4 networking without sudo** — slirp-style NAT with DHCP, DNS
  and ICMP next to virtio-net; host→guest `-p host:guest` forwards; no root
  helper or kernel extension. Measured 0.7 ms per tiny GET and **556–714
  MiB/s** for a 50 MiB download; `socket_vmnet` mode for a real LAN address.
- **Egress policy** — `--net full|none|dev|llm|allow:<domains,cidrs,port:N>`
  (also JSON or `@file`) enforced by the gateway: DNS QNAME checks (denied
  names get in-band `REFUSED`, allowed A records feed the IP allowlist for
  their TTL), denied TCP gets RST, denied UDP gets ICMP administratively
  prohibited, and host LAN / link-local / cloud-metadata ranges are blocked
  even in `full` unless `--allow-lan` or an explicit CIDR is given. Live
  updates via `flint net policy NAME [SPEC]`, `flint net log NAME`,
  `net.denied` events, `GET/POST /v1/vms/{key}/net` and `/net/log`. Presets
  live in `crates/flint-net/presets.json` and are shipped in
  `share/flint/presets.json` (with an embedded fallback).

### Images, build, and the built-in agent image

- **OCI images** — `linux/arm64` pull with resumable, digest-verified layers,
  whiteout-aware flattening, ext4 build without sudo, APFS clone per VM, image
  config preserved (entrypoint/cmd/env/workdir/user); image schema 3 with
  automatic rebuild from cached layers, `flint pull --refresh`; `flint images
  import NAME disk.ext4` for prebuilt arm64 ext4 disks; `images rm`.
- **`flint build`** — build images from a small Flintfile (`FROM`, `RUN`,
  `COPY`, `ENV`, `WORKDIR`, `USER`, `CMD`, `ENTRYPOINT`, `DISK`) in a throwaway
  microVM with streamed step progress, whole-build recipe caching, and failure
  cleanup.
- **Built-in `agent` image** — `flint run agent` and `flint workspace create
  --image agent` build `images/agent/Flintfile` on first use (~2m10s–2m44s on
  the M1 Pro; 12 GiB sparse disk, ~3.0 GB allocated; cached rebuild 1 ms) and
  cache it as `agent`: Ubuntu 24.04 with git/build tools, Python 3.12 + uv,
  Node 22 + pnpm, Go, Docker CLI, and the Claude Code, Codex and opencode CLIs,
  running as a non-root `agent` user in `/work`. The recipe ships at
  `share/flint/Flintfile` (embedded fallback); no keys or credentials baked in.

### Daemon and CLI

- **`flintd`** — HTTP/1.1 + JSON API v1 on `~/.flint/flintd.sock` (0600),
  SQLite state, lifecycle, image store, snapshot/fork management, workspaces,
  secrets, SSE events, launchd install, CLI auto-start, orphan sweep/adoption
  after restart, graceful stop via the agent, and per-VM short socket paths
  under `/tmp/flint-<uid>/`.
- **`flint` CLI** — `run`, `exec`, `shell`, `connect` (raw guest vsock), `cp`
  (files and directories via streamed tar), `ls`/`ps` with label filters,
  `inspect`, `logs` (guest and `--vmm`), `stop`/`start`/`rm`, `snapshot`,
  `snapshots ls|inspect|rm|prune`, `fork`, `pull`, `images [import|rm]`,
  `build`, `events`, `info`, `doctor`, `net policy|log`, `mcp`, `workspace
  …`, `daemon status|start|stop|restart|install|uninstall|config`,
  `completions`. Human output by default, `--json` on read commands. `flint
  run` auto-pulls missing images (progress on stderr; `-q` silences it) and
  runs the image's default command when none is given.

### Workspaces (Epic 1)

- **Persistent agent workspaces** — `flint workspace create NAME` creates a
  named, persistent microVM with its own disk, a project under `/work`, warm
  stop/resume (snapshot of memory+disk; resume ~20–50 ms; 26–40 ms captures in
  the docs), and managed secrets.
- **Clone mode and live edit mode** — `--repo PATH|URL` copies or clones a
  repo into the guest (uncommitted changes included; base commit recorded),
  or `--mount HOST:/work` shares the host directory with virtio-fs. `workspace
  diff` shows the guest diff; `workspace pull --branch B` commits the guest tree
  into a new branch in the host repo without touching the host working tree.
- **Fork parallel attempts** — `workspace fork NAME -n N` checkpoints the
  workspace and restores parallel clones (4 forks in 158 ms in the docs
  capture), clearing secrets by default (`--keep-secrets` to retain); fork
  guard for writable host mounts (`--allow-shared-writes` to override).
- **Secrets** — stored 0600 outside the VM disk, delivered over vsock, exported
  as default env for exec and mirrored as 0600 files in `/run/secrets`;
  `workspace secrets set|unset|ls` update a running workspace live; listings
  and events contain names only; secrets are cleared before snapshots.
- **Ports, idle, GC, MCP** — `-p host:guest` forwards tied to a workspace are
  bound on create/start, closed on stop, re-bound on resume, and a connection
  to a forward transparently resumes an idle-paused workspace. `--idle` /
  `FLINT_IDLE_PAUSE_SECS` auto-pause idle workspaces. `workspace ls --size`,
  `workspace gc` (orphan `ws-fork-*` snapshots and stale secret dirs).
  `flint mcp` is a stdio MCP server exposing workspace create/exec/read/write/
  fork/diff/pull/rm tools.

### Host directory sharing (virtio-fs)

- **`--mount HOST:GUEST[:ro]`** — one or more shares, canonicalized and
  persisted, present on create, cold start and warm restore; changes on either
  side are visible immediately; open files and directory streams survive
  snapshot/restore; host shares are validated before every start (friendly
  error naming the path). Read-only shares fork freely; writable shares refuse
  forks unless `--allow-shared-writes`.
- **Measured**: large sequential I/O 1–2 GiB/s write+fsync and 5+ GiB/s direct
  read from host page cache; metadata-heavy workloads pay one synchronous FUSE
  round trip per operation — 2,000 serial file creates took 532 ms on a live
  mount vs 27 ms in clone mode (~0.26 vs ~0.011 ms per file).

### Fixed (found and fixed during pre-release testing)

- **virtio-blk data loss.** The device rejected any request descriptor larger
  than 1 MiB with `VIRTIO_BLK_S_IOERR`, but Linux virtio-blk submits 4 MiB
  descriptors for large reads/writes. ext4 logged `failed to convert unwritten
  extents ... potential data loss` and large files (packages, `python3`,
  imported images) became holes/zeros after `flint stop` + import/reboot. Fixed
  by copying descriptor data in bounded 1 MiB chunks (reads, writes and
  `GET_ID`) instead of rejecting or pre-allocating the whole descriptor.
- **Guest sync now reaches the host.** `VIRTIO_BLK_F_FLUSH` is advertised, so
  guest `sync`/fsync sends `VIRTIO_BLK_T_FLUSH` and the VMM `fsync`s the disk
  (previously the handler existed but the feature was never offered). Includes
  lane/blkflush (8dc3c7d) with attribution; the device also `sync_all`s on drop.
  `flint stop` now asks the guest agent to sync and power off first, falling
  back to the control stop/signals, so guest page-cache data is flushed.
- **Idle guests burning a host core.** The virtio-vsock event queue completed
  every posted buffer with `len = 0`, causing a kernel-speed refill loop. Fixed.
- **Restore latency.** Virtio devices now re-assert their IRQ lines after GIC
  restore, taking restore → first reply from 225 ms to 18.9 ms p50; the vsock
  transport is reset on restore so clones start with clean connections.
- **Exec waits** use a threadless path (0.66 ms round trip p50); per-VM unix
  sockets moved to short paths under `/tmp/flint-<uid>/` to stay under the
  104-byte AF_UNIX limit; per-VM disk clones are writable while the image base
  stays read-only; the client leaves no unconsumed bodies on bodyless
  endpoints; failed VM creates remove half-created directories; concurrent fork
  name reservation is atomic; multi-vCPU IRQ handling fixed.
- **Data-integrity regression test.** `tests/e2e-mac.sh` writes 4×16 MiB files,
  syncs, stops the VM, imports its disk, boots it and verifies `sha256sum -c`.

### Benchmarks and docs

- **Benchmark harness and official run** — `bench/bench.py` (cold boot,
  restore, fork fan-out, density, 1000-cycle soak, 4-vCPU soak, network) with a
  publishable-window gate (load < 8, zero foreign VMMs), `bench/report.py`
  HTML/feed reports, and the gated 2026-12-14 results with raw JSON in
  `bench/results/`. Full tables, distributions and outliers in
  `docs/benchmarks.md`.
- **Documentation** — README, getting started, architecture, snapshots/forks,
  workspaces, virtio-fs, CLI and API reference, networking, benchmarks, FAQ,
  security policy, contributing (DCO), code of conduct, a 60-second demo
  script, and a first-run DX review.
- **Packaging and CI** — `scripts/release.sh` builds the signed macOS arm64
  tarball (binaries + kernel + agent + `Flintfile` + `presets.json` in
  `share/flint/`, verified signature/entitlement and sha256),
  `crates/flint-agent/scripts/build-agent.sh` reproducible agent build,
  `install.sh` (curl-to-shell, no sudo, sha256 enforced, asset checks),
  Homebrew formula (`packaging/homebrew/flint.rb`), Linux/macOS CI with
  supervised HVF runner gating, and a tag release workflow that builds the
  kernel on Linux and the tarball on macOS.

### Known limitations

- Apple silicon + macOS 15+ only; ARM64 Linux guests only (no x86-64
  emulation, no Intel/Linux hosts).
- Trusted workloads only: the guest is not yet a security boundary against the
  host. Do not run untrusted code.
- Snapshots and forks via the CLI are limited to VMs with at most 2 vCPUs in
  this release (the 4-vCPU restore soak passes 200 sequential + 4×16 concurrent
  restores, but the CLI guard stays).
- Restore outliers (pre-prefetch historical caveat, not re-measured with
  prefetch): the first restore after the snapshot memory file leaves the page
  cache took 0.2–1.2 s in soak warmups, and about one restore in 500 shows a
  ~1 s first reply (under investigation; medians are unaffected).
- Userspace networking is IPv4-only; `-p` forwards bind host loopback;
  `socket_vmnet` needs its privileged daemon.
- Snapshots are host- and VMM-build-specific (no host fingerprint check yet)
  and plaintext at rest; secrets are scrubbed before snapshots but running
  processes keep whatever was in their memory.
- Live virtio-fs mounts are slower than clone mode for metadata-heavy
  workloads (thousands of tiny files); use clone mode or a cache mount there.
- Docker runs inside a guest with its own `dockerd`; flint is not a container
  runtime and does not manage images, volumes or containers for you.
- The daemon API is a unix socket (0600); no TCP listener or bearer token yet.
  Diff snapshots are not exposed by the CLI.
- The built-in `agent` image contains the CLIs but no credentials; bring your
  own API keys via workspace secrets.
[0.4.1]: https://github.com/codyde/flintvm/releases/tag/v0.4.1
[0.4.0]: https://github.com/codyde/flintvm/releases/tag/v0.4.0
[0.3.11]: https://github.com/codyde/flintvm/releases/tag/v0.3.11
[0.3.10]: https://github.com/codyde/flintvm/releases/tag/v0.3.10
[0.3.9]: https://github.com/codyde/flintvm/releases/tag/v0.3.9
[0.3.8]: https://github.com/codyde/flintvm/releases/tag/v0.3.8
[0.3.7]: https://github.com/codyde/flintvm/releases/tag/v0.3.7
[0.3.6]: https://github.com/codyde/flintvm/releases/tag/v0.3.6
[0.3.5]: https://github.com/codyde/flintvm/releases/tag/v0.3.5
[0.3.4]: https://github.com/codyde/flintvm/releases/tag/v0.3.4
[0.3.3]: https://github.com/codyde/flintvm/releases/tag/v0.3.3
[0.1.3]: https://github.com/codyde/flintvm/releases/tag/v0.1.3
[0.1.2]: https://github.com/codyde/flintvm/releases/tag/v0.1.2
