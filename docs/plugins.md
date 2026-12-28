# Plugins

**Status: preview, milestone 4 of 5 (end-to-end Mac).** `flintvm plugin`
installs, runs, logs in, upgrades (rolling back by itself) and removes
plugins (even offline) as per-user LaunchAgents with Keychain-brokered
credentials, gives a plugin's declared service its own namespace in
flintvmd, keeps it running across logins and daemon restarts, and reports
its health in `status` and `flintvm doctor`. Not yet: Developer ID and
notarization checks (milestone 5).
The design is in [design/plugins.md](design/plugins.md).

A flintvm plugin is native software from a publisher you trust, such as a
connector that links this Mac to a hosted service. The publisher hosts one
signed TOML manifest that pins every program by URL, SHA-256 and
architecture and declares every job, file, network destination, VM grant
and Keychain item. flintvm verifies it, compiles it into a plan you can
read, and installs exactly that plan as per-user LaunchAgents. No `sudo`, no install scripts, no `curl | sh`.

flintvm has no built-in knowledge of any plugin or publisher. A short name
is only a lookup in a signed index: by default the flintvm index at
`https://flint.hatchway.run/plugins/index.toml`, whose public key is built
into flintvm.

## Trust model, in one paragraph

Plugins run **as you, at login**, like software installed with Homebrew.
Signatures prove who published a release and that nobody changed it; they do
not prove the software is benign. What flintvm controls is what it grants:
the files it writes, the jobs it creates, which VMs a plugin may manage
through flintvmd, which Keychain items each program may read. It does not
sandbox the programs themselves. Install a plugin only if you would install
that publisher's app.

## For users

### Review a plugin by URL

Get the publisher's **minisign public key** from somewhere you trust (their
website over HTTPS, their docs, a colleague) and the manifest URL:

```sh
flintvm plugin install https://example.com/flintvm/plugin.toml \
  --publisher-key RWQp5j5aWdWERXNEEinVZ36Q5Zizlf36X/QbUsmQkfY/SUqk2sH9DeDo --plan
```

`--publisher-key` takes the `RW…` key or the path to a minisign `.pub` file.
`--plan` changes nothing. Drop it to install (below).

### Review a plugin by name

```sh
flintvm plugin install hatchway --plan
```

Names resolve through **the flintvm index**: a signed, expiring list at
`https://flint.hatchway.run/plugins/index.toml` that maps a name to the
publisher's manifest URL and key. flintvm checks it against the index key
built into this release, refuses an expired copy or one older than a copy
this Mac has already seen, and the plan says where the name came from
("from the flintvm index (flint.hatchway.run) v7 …"). No configuration is
needed. To see what's listed:

```sh
flintvm plugin search            # everything in the index
flintvm plugin search hatch      # names containing "hatch"
flintvm plugin index show        # the same, with version, expiry and key
```

If the index can't be reached, has expired or was rolled back, `install`
stops with `index_unavailable`, `index_expired` or `index_rollback`; you can
always install by URL with the publisher's key instead.

A private index (or a test one) replaces the built-in one:

```sh
export FLINTVM_PLUGIN_INDEX=/path/to/index.toml     # or an https:// URL
export FLINTVM_PLUGIN_INDEX_KEY=RW…                  # the index's minisign key
```

`FLINTVM_PLUGIN_INDEX_KEY` alone keeps the built-in URL and replaces only its
key.

### Reading the plan

Everything in the plan is computed from the manifest's typed fields. The
publisher's `description` is shown in quotes and labelled "publisher text;
grants nothing".

| Section | What it tells you |
|---|---|
| header | name, version, release counter, publisher ID, verified key ID and fingerprint |
| `Signed` / `Source` | the manifest digest the signature covers; URL or index it came from |
| `Files` | every path under `~/.flintvm/plugins/NAME/` with mode and SHA-256, plus generated config file contents |
| `Agents` | each LaunchAgent: label, the exact argv and env (nothing else is inherited), restart policy, readiness check, credential grants, and the launchd definition |
| `Login` / `Revoke` | the login helper's argv, the only origin the browser may open, scopes, outputs |
| `Remote` | host network destinations the programs declare, where flintvm downloads from, loopback listeners. Declarations, not a firewall |
| `Reports` / `Config` | what the plugin reports to its service and which config documents its service may push |
| `Downloads` | every artifact: kind, installed size and SHA-256, mode for `file` artifacts (and whether that makes it executable on this Mac), and for compressed ones the download's size and SHA-256 as well; the summary shows the total download and installed sizes |
| `Internet` | shown only when the plugin is granted `full` egress: "boxes this plugin creates can reach the whole internet (not your LAN or this Mac)" |
| `VMs` | the flintvmd operations granted, VM/CPU/memory ceilings, images by digest, guest ports, egress presets |
| `Keys` | each Keychain item, who writes it and who may read it |
| `Settings` | each setting's value and where it came from (default, local hostname, `--set`) |
| `Never` | what this plugin cannot do through flintvm |
| `Digest` | the consent digest (below); `--accept-plan-digest` takes it |

`--set KEY=VALUE` changes a declared setting (typed and range-checked).
`--json` prints the plan, its digest and the verified artifacts as JSON.
All publisher text is escaped: control characters, bidi overrides and
zero-width characters show as `\u{…}`.

### What gets checked, in order

1. The manifest and `plugin.toml.minisig` are fetched over HTTPS (no
   redirects, size-limited) and the signature is verified over the exact
   bytes **before any field is read**.
2. The manifest is parsed strictly: unknown fields, unknown enum values,
   oversized lists and invalid references are refused, naming the field.
3. The key embedded in the manifest must equal the key you trusted; an
   index-resolved manifest must have the indexed name.
4. Plugin API, `min_flintvm` and target architectures must match this flintvm.
5. Downgrades and replays are refused: a lower `release` than an installed
   one, the same `release` with different bytes, or a release below the
   index's signed `min_release`.
6. Every artifact is downloaded into a private temporary directory, checked
   for size, SHA-256 and type (arm64 Mach-O executable, ext4 disk, or, for a
   `file`, size and SHA-256 only), and the directory is deleted. A compressed
   artifact is checked twice: the download against its pinned hash and size
   first, then the decompressed file against its own. `--plan` writes nothing
   to `~/.flintvm`; an artifact identical to one in an installed release is
   checked there instead of downloaded.

**Downloads during install and upgrade.** Downloads go through
`~/.flintvm/plugins/.downloads/`, keyed by their SHA-256: one that is
interrupted (network, Ctrl-C) resumes where it stopped the next time you run
the command, if the server answers range requests (else it starts over), and
nothing is used before it is verified. The cache is emptied once the release
is installed (and anything older than a week is dropped). An artifact whose
SHA-256 matches one in an installed release (an unchanged guest image, say)
is taken from there and re-verified, never downloaded again. Guest images and
files are written sparse: runs of zeros stay holes (on APFS, runs of about
16 MiB or more; ext4's free space comes in such runs), so a mostly empty
5 GiB ext4 image takes about the space its data needs (flintvmd clones it,
so VM disks share those blocks too).

### Install

```sh
flintvm plugin install https://example.com/flintvm/plugin.toml --publisher-key RW…
```

flintvm verifies everything as above, shows the consent summary and asks
`Install and enable at login? [y/N]`. Then it:

1. downloads and verifies the programs into `~/.flintvm/plugins/NAME/releases/<release>/`;
2. runs the publisher's login program, if any: you see
   its page and a code to compare (the browser opens on a
   Mac desktop session) and approve once. The program hands its secrets to
   flintvm, which stores them in your login Keychain;
3. writes config files and one LaunchAgent per service
   (`~/Library/LaunchAgents/org.flintvm.plugin.NAME.SERVICE.plist`);
4. starts the services in order and waits for each to report ready.

```text
Downloading
  ✓ hello-agent  verified · 5.2 MiB

Signing in
  Approve this Mac in the browser page that just opened
    https://example.com/device
  Check that it shows this code (expires in 10 min)
    ABCD-EFGH
  ✓ Approved

Starting services
  ✓ web          ready

✓ Installed hello-agent plugin 0.1.0 · enrolled as studio-1
  flintvm plugin status hello-agent
```

Without a terminal (a pipe, a CI log) each step is one plain line instead.

The services start again at every login. Running the same install again
verifies and repairs; it never enrols twice.

**If it is interrupted** (Ctrl-C, a crash, a closed laptop), run the same
command again: it resumes from the last completed step with the same
installation, so the publisher sees one installation. A login that finished
is never repeated; one interrupted mid-login asks you to approve again. If a
service doesn't become ready, its jobs are stopped and the enrolment kept;
`flintvm plugin logs NAME` shows why and `install` resumes.

**Unattended installs** (scripts, provisioning) can't answer the prompt.
Review the plan, then pass its digest:

```sh
flintvm plugin install URL --publisher-key KEY --plan          # ends with the digest
flintvm plugin install URL --publisher-key KEY --accept-plan-digest sha256:…
```

The **consent digest** binds exactly three things: the signed manifest bytes
(their SHA-256), the publisher key that verified them, and your `--set`
values. Every grant in the plan follows from those, and none of them depends
on the machine, so one reviewed digest installs the same release the same way
on every Mac. A new release, a different key or a different `--set` gives a
different digest and is refused (`digest_mismatch`): a digest can never
accept grants you didn't review. Paths, the hostname-derived defaults and the
URL the bytes were served from are not part of it.

### Run, inspect, log in, upgrade, remove

| Command | What it does |
|---|---|
| `flintvm plugin ls` | installed plugins: version, release, publisher, state, enrolled identity |
| `flintvm plugin status NAME` | each job (loaded, pid, last report and its age), the program's channel, its flintvmd link and sessions, Keychain items (stored, missing or needs approval; never values, and checked non-interactively, so it never waits on a Keychain dialog), the last failed upgrade, pending remote revokes, everything that needs attention and the one command to run next |
| `flintvm doctor` | also checks every installed plugin (services ready, flintvmd sessions, first problem and its fix), pending remote revokes, and that plugins are reconciled at login |
| `flintvm plugin logs NAME [--service ID] [--tail N] [-f]` | service output, launcher and login logs; credential values are replaced by `[redacted]`. Each log rotates at 1 MiB and keeps 3 old files (`.log.1`–`.log.3`); lines over 16 KiB are cut |
| `flintvm plugin approve NAME [--signing]` | once, after upgrading from flintvm 0.3.4 or earlier: lets this flintvm read the plugin's Keychain items without ever asking again (and with `--signing`, your publisher and index signing keys). macOS asks at most once per item; choose Allow. Each item is then stored again as one this flintvm owns, and services that stopped with `needs-approval` start. See [Keychain dialogs](#keychain-dialogs) |
| `flintvm plugin restart NAME [--service ID]` | starts the jobs again, in order, waiting until each is ready; clears a crash loop. `--stale` (no NAME): every plugin whose services still run a different flintvm than this one or flintvmd |
| `flintvm plugin auth NAME [login\|status\|logout]` | `logout` stops the jobs, revokes the remote identity and deletes the Keychain items (files stay); `login` signs in again with the same installation and restarts |
| `flintvm plugin set NAME KEY=VALUE... [--plan]` | changes settings of the installed release (no network). Each value is checked against the setting's type and bounds; the plan is rendered again; grants the new values add (a higher `max_vms` through `${config.KEY}`, say) are listed and need consent or `--accept-plan-digest`, while lowering asks nothing. Then config files and jobs are rewritten, the services affected restart (all of them if a config file changed, flintvmd clients if VM limits changed, otherwise those whose job changed), and the receipt records the values; if that fails, the previous values are restored. `--plan` shows the changes, grants and restarts. `install --set` on an installed release refuses and points here |
| `flintvm plugin config NAME` | each setting's current value, `set` or `default`, and what it accepts (`1-4`, `hello \| howdy`); `status` shows the same |
| `flintvm plugin upgrade NAME [--set K=V] [--plan]` | installs the publisher's newer release from the pinned URL and key, keeping your settings (`--set` changes some in the same step; with no newer release it is `plugin set`). No prompt if it asks for nothing new; new grants (destinations, credentials, operations, higher limits, new jobs) are listed and need consent or `--accept-plan-digest`. If anything after the old release stops fails (config, image registration, a job that doesn't report ready), the previous release is restored by itself, without asking again, and `status` says what failed. Never installs an older release |
| `flintvm plugin rm NAME [--purge]` | stops and unloads the jobs, revokes the remote identity (if the plugin says to), deletes its Keychain items, plists, programs, config and registered guest images. Data the plugin declares as retained stays unless `--purge` (asks first; `--yes` to skip). If the publisher's hub is unreachable, everything local is removed anyway and the revoke is kept pending (see below) |
| `flintvm plugin reconcile` | makes the LaunchAgents match what is installed: restarts missing jobs, stops logged-out ones, removes plists of plugins that are gone, and retries pending remote revokes. A small `org.flintvm.plugins.reconcile` agent runs it at login (and every 15 minutes while a revoke is pending) |

For a plugin that manages VMs, `install`, `upgrade`, `set` and `restart` start
flintvmd when it isn't running. If it can't start, they stop there: nothing is
downloaded and the running release is left alone.

### Upgrades and running services

A plugin's services keep running the flintvm they started with until they
restart. Upgrades take care of that:

* `install.sh` restarts plugin services onto the new flintvm (`flintvm
  plugin restart --stale`) and tells you if flintvmd is still the old one;
* `flintvm daemon start` and `daemon restart` restart plugin services whose
  launcher doesn't match the flintvmd that just started;
* from 0.3.6 a launcher also notices its `flintvm` being replaced on disk
  and exits so launchd starts the new one, and it proves its flintvmd link
  every 30 s with a real request: if requests keep failing while flintvmd
  answers, it exits and is restarted instead of handing out connections
  that don't work.

`flintvm plugin status` shows each service's launcher version and whether a
real request through flintvmd worked (`flintvmd works (a request answered
12s ago)`), and flags `launcher older than flintvmd` with the command that
fixes it.

### Keychain dialogs

flintvm never shows a Keychain dialog in normal use, and nothing waits on
one. Every Keychain access by `status`, `doctor`, the launcher and the
credential broker is non-interactive: an item flintvm may not read fails at
once instead of asking. (`status` shows no values; it reads one only to tell
a stored item from a deleted one.)

Plugin credentials live in your login Keychain (service
`org.flintvm.plugin.v2`). macOS lets a program read an item without asking
when the item's access list trusts it. Releases from 0.3.5 on are signed with
the project's Developer ID and a fixed identifier, and an item flintvm
stores trusts flintvm by that identity, so **upgrades keep access**: the next
release reads the same items with no dialog, in Terminal or as a background
service.

Items stored by flintvm 0.3.4 and earlier (ad-hoc signed; service
`org.flintvm.plugin`) trust only the exact build that wrote them. After
upgrading, a service that reads one stops at once with `needs-approval`
instead of waiting on a dialog nobody sees, and `status` says
`credential needs approval`. Run once, in Terminal:

```sh
flintvm plugin approve NAME          # e.g. hatchway; add --signing for your signing keys
```

macOS asks once per item (choose Allow). flintvm then stores each as a new
item it owns, so it never asks again, and restarts the services that were
waiting. Builds you make yourself are ad-hoc signed and look like a new app
to the Keychain each time; `approve` works for them too.

**Deleting across releases.** macOS lets only the exact build that created
an item delete it, whatever its access list says. When a later release
removes a credential (`rm`, `auth logout`, or `approve` retiring an older
copy) and the delete is refused, flintvm overwrites the value instead: the
secret is gone, the item reads as missing, and a later login reuses it. The
empty item's name stays in your Keychain; delete it in Keychain Access if
you like.

**Offline removal.** When `rm` can't reach the publisher's hub, it still
removes the jobs, plists, programs, config and data, and keeps only what the
revoke needs: the login program's own Keychain items and a copy of the
verified manifest and revoke program under `~/.flintvm/plugins/.revoke/`.
`plugin ls`, `status` and `doctor` show it as pending; reconcile retries it
(re-hashing the kept program first) and deletes the rest once the hub
confirms. `flintvm plugin rm NAME` retries at once; `flintvm plugin rm NAME
--abandon-revoke` gives up (the publisher may then still list this Mac).

**Logins and daemon restarts.** Jobs are LaunchAgents with `RunAtLoad`, and
the reconcile agent repairs anything missing at login. A plugin's flintvmd
client isn't started until flintvmd answers (`status` shows `waiting` and
suggests `flintvm daemon start`); when flintvmd restarts, the launcher mints
a new session on the next request, so the service carries on.

`~/.flintvm/plugins/NAME/` holds `receipt.json` (the active release, pinned
key and digest, public login outputs), `journal.json` while an install or
upgrade is in progress, `releases/`, `config/`, `state/` (the plugin's own
data), `logs/`, `health/` and `r/` (sockets). Plugins install into
`~/.flintvm` only: launchd starts them at login without your shell's
environment, so a custom `FLINTVM_DATA_DIR` is refused (`data_dir_unsupported`).

### VMs a plugin manages

A plugin that declares `[flintvmd]` gets its own namespace: it sees and
manages only the VMs, snapshots and images it created, within the quotas
the plan showed you. In `flintvm ls` they appear as `plugin.<tag>.<name>`
(you keep full control of them; `flintvm rm` works as usual). The plugin
can't see your VMs, workspaces or another plugin's. Its guest images are
registered with flintvmd by digest at install and upgrade, so flintvmd must
be running (`flintvm daemon start`).

Guest images can stay small to download: a plugin that declares
`max_disk_gib` (and a default `disk_gib`) gets VM disks grown to that size,
and the guest's filesystem grows with them at boot. The plan says "disks up
to N GiB each"; a larger cap in an upgrade asks again. Disks are sparse
files, so they only use the space the guest writes. A manifest using these
fields needs flintvm 0.3.1 or newer (`min_flintvm = "0.3.1"`); older versions
refuse it as an unknown field.

A plugin that runs a service for its boxes on the Mac (a model gateway on
`127.0.0.1:11435`, say) declares `host_ports = [11435]` under `[flintvmd]`.
Its boxes can then open TCP connections to `10.0.2.2:11435`, on top of their
egress preset (also with `none`); every other port on the host stays closed
to them, and UDP to the host stays blocked. Your own VMs are unaffected. The
plan says "boxes can reach host port 11435 on this Mac", and an upgrade that
adds or changes a port asks again. If an upgrade drops a port, boxes and
snapshots created with it are refused at start and fork until the plugin
recreates them. Needs flintvm 0.3.2 or newer (`min_flintvm = "0.3.2"`).

By default a plugin's boxes reach only the `dev` allowlist (package
registries and git hosts) or `llm`, or nothing. A plugin whose boxes need the
open internet (a browser in the box, say) declares `egress = ["full", …]`
under `[flintvmd]`. That is a grant you consent to: the plan shows an
`Internet` row, "boxes this plugin creates can reach the whole internet (not
your LAN or this Mac)", and an upgrade that adds it asks again (or needs
`--accept-plan-digest`). `full` covers the other presets, so its boxes may
also be created with `dev`, `llm` or `none`. It is the internet only: the
LAN, link-local, metadata and loopback ranges stay blocked, and this Mac is
reachable only on the plugin's declared `host_ports` (flintvmd gives these
boxes the policy `full,host:none`, which is also the default for your own VMs). If an
upgrade drops the grant, boxes and snapshots the plugin made with it are
refused at start and fork; boxes you adopted into the plugin are not
affected. Needs flintvm and flintvmd 0.3.9 or newer (`min_flintvm = <!-- set-version: keep -->
"0.3.9"`); restart flintvmd after upgrading (`flintvm daemon restart`), or an <!-- set-version: keep -->
older one refuses the plugin's session. <!-- set-version: keep -->

* `flintvm plugin rm NAME` ends the plugin's daemon access at once and lists
  the VMs it leaves behind; they stay until you remove them.
* `flintvm plugin adopt NAME VM...` moves existing VMs of yours (and their
  snapshots) into a plugin's namespace, for example boxes a host created
  before the plugin existed. It is the only way a VM changes hands; VMs
  already owned by a plugin and workspace VMs are refused.

### Migrating boxes from another store

A host connected with `hatchway hosts connect` (and any flint 0.1 setup)
keeps its VMs in its own flint data directory, not in flintvmd's. To bring
them along:

```sh
flintvm plugin adopt NAME --from-data-dir DIR VM...   # [--from-image-store DIR]
```

It imports stopped VMs from `DIR` (the other store's data directory, with
its `state.db` and `vms/`) into flintvmd and stamps them with the plugin's
installation in the same step, per VM:

* refused while the other store's daemon is serving it or any of its VMs
  run, for VMs that aren't stopped, workspace VMs, VMs already moved, and
  names or IDs that exist here;
* the VM's directory (disk, logs, snapshots and their chains) is copied
  (APFS clones: no extra space until either side writes), its image base if
  flintvmd doesn't have it, and its kernel unless an identical one is here
  (snapshots need the exact kernel); absolute paths in the rows, JSON
  metadata and symlinks are rewritten, including 0.1's `share/flint/`;
* the VM and its snapshots are recorded in one transaction; only then is the
  source row marked `flint.moved_to=<data dir>` (if that fails, the import is
  undone). The source files stay: delete the old directory when you no longer
  need it.

The 0.1 layout and 0.2's are both understood. The daemon API is
`POST /v1/vms/import` (PROTOCOL.md §6).

### Errors

Failures print `error[CODE]: message` and a `hint:` and exit 1; with
`--json` they are `{"error","code","hint"}` on stderr. Codes are stable:

| Code | Meaning |
|---|---|
| `publisher_key_required` | a URL install needs `--publisher-key` |
| `key_invalid`, `key_unsupported` | the key is not an Ed25519 minisign public key |
| `signature_missing` | no `FILE.minisig` next to the manifest or index |
| `signature_invalid` | the file changed after signing, or the signature is malformed |
| `signature_wrong_key` | signed by a different key than the one you trusted |
| `key_mismatch` | the manifest names a different publisher key than the one that verified it |
| `key_changed` | an installed plugin is pinned to a different key |
| `manifest_invalid`, `manifest_too_large`, `schema_unsupported` | the manifest broke a schema rule (the message names the field or line) |
| `path_unsafe` | a declared path escapes the plugin directory |
| `socket_path_too_long` | a `${run}/…` socket path exceeds macOS's 104-byte limit |
| `plugin_api_unsupported`, `flintvm_too_old`, `platform_unsupported` | this flintvm or Mac cannot run the release |
| `downgrade_refused`, `release_replayed` | an older or replayed release was served |
| `url_invalid`, `fetch_failed`, `fetch_too_large`, `redirect_refused` | download problems |
| `artifact_hash_mismatch`, `artifact_size_mismatch`, `artifact_arch_mismatch` | a downloaded program is not what the manifest pins |
| `index_unavailable`, `index_invalid`, `index_expired`, `index_rollback`, `index_mismatch`, `plugin_not_found` | short-name lookup problems |
| `setting_invalid` | a `--set` key or value is not allowed |
| `consent_required`, `consent_declined`, `digest_mismatch` | no terminal to ask (pass `--accept-plan-digest`), you said no, or the digest is for another plan |
| `use_upgrade` | a newer release of an installed plugin: `flintvm plugin upgrade NAME` |
| `plugin_busy` | another flintvm command is changing this plugin |
| `not_installed`, `data_dir_unsupported` | no such plugin; plugins live in `~/.flintvm` |
| `auth_failed`, `auth_protocol`, `needs_auth` | the login program failed (its code is in brackets, e.g. `[grant_denied]`), broke the protocol, or the plugin needs `auth NAME login` |
| `keychain_unavailable`, `keychain_failed` | the login Keychain is locked or refused; there is no plaintext fallback |
| `keychain_needs_approval` | an item stored by an older flintvm build (or the Keychain is locked): `flintvm plugin approve NAME` (`--signing` for signing keys) |
| `launchd_failed`, `service_unready` | a job could not be loaded (log in to the desktop first), or didn't report ready in time; `plugin logs` shows why |
| `upgrade_failed` | the new release failed and the previous one was restored |
| `set_failed` | `plugin set` could not apply the new values; the previous ones were restored |
| `artifact_changed` | an installed program or manifest no longer matches what was verified |

### Guest image setup

Before consent, Flint lists the prebuilt images it will register, their sizes when known, and publisher-declared capabilities. These claims are not runtime health checks. When offered a choice, select a profile by number or enter `q` to cancel. Review the resulting plan before confirming. For automation, pass the same `--set profile=web` (or the publisher's setting) to both `install --plan` and `install --accept-plan-digest …`. Repeat that setting if resuming before a receipt was written. Repair uses the installed profile, not a new selection.

## For publishers

### Optional image profiles

Bake and sign images at publish time. Flint never executes publisher-provided build commands on the user's Mac. Add `capabilities = ["terminal", "browser"]` to a `guest-ext4` artifact to describe its contents. To offer mutually exclusive profiles, declare one artifact per profile and add these fields to the corresponding tables:

```toml
[config.profile]
type = "enum"
values = ["base", "web"]
default = "base"

[flintvmd]
# ... existing grants ...
images = ["base", "web"]
image_setting = "profile"
```

Omit `flintvmd.defaults.image`; the selected ID becomes the default. The enum must match the image IDs in order. Only the selected image from that list is downloaded, verified, registered and granted. Use `${config.profile}` in service arguments instead of hardcoding an image ID. Without `image_setting`, all listed images remain required. Older clients reject unknown fields, so publish these manifests only to compatible clients.

Publishing is three commands once your artifacts are built and `plugin.toml`
is written:

```sh
flintvm plugin sign plugin.toml                         # 1. sign (creates your key the first time)
flintvm plugin index add acme-agent https://acme.example/flintvm/plugin.toml   # 2. index owner only
# 3. upload plugin.toml, plugin.toml.minisig and the artifacts (and index.toml + .minisig)
```

### 1. Keys: there is no key step

`flintvm plugin sign` makes your signing key the first time it signs for a
publisher ID: an Ed25519 minisign key whose secret goes only into your login
Keychain (service `org.flintvm.plugin-signing.v2`, account = your publisher ID,
usable by flintvm without asking; other apps must ask). It never touches
disk. It prints one line, once:

```text
Created a signing key for com.acme in your Keychain. Public key: RW… (also written into the manifest).
```

Every later run reuses it silently. Publish the public key where users can
find it independently of your manifest URL:

```sh
flintvm plugin sign --print-public-key --publisher com.acme   # minisign .pub format
```

**Losing the Keychain key means rotating keys**, and rotation needs every
user to trust a new key (it is not automated yet). `--print-public-key` backs
up only the *public* half. To keep the secret, export it deliberately, once,
to offline storage (an encrypted disk or a password manager, never a
repository):

```sh
flintvm plugin sign --export-secret-key acme.key --publisher com.acme   # 0600, warns loudly, never overwrites
```

**CI and Linux.** Set `FLINTVM_SIGNING_KEY` to the secret (the base64 line of
an exported key, kept in your CI's secret store); flintvm uses it instead of
the Keychain and says so in one line. Or pass `--key-file KEY` (mode 0600
required). Without a Keychain flintvm never creates a key file for you; it
stops with this hint instead.

### 2. Build the artifacts

Host programs are final, signed arm64 macOS executables (`aarch64-apple-darwin`;
universal binaries with an arm64 slice are accepted). Guest images are arm64
Linux ext4 disks (`aarch64-unknown-linux`). No archives, installers, scripts
or wrappers: each artifact is one file that flintvm downloads and checks.
Developer ID and notarization checks arrive with installation (milestone 2);
plan for them now.

```sh
scripts/plugin-sign.sh hash dist/acme-agent    # prints sha256 = "…" and size = …
```

**Compressed artifacts** (flintvm 0.3.8+). Large guest images download much <!-- set-version: keep -->
faster compressed. Compress with zstd, keeping the window at the default
128 MiB or below (`--long` up to 27; flintvm refuses frames that need more
memory), and declare both files:

```sh
zstd -19 -T0 --long=27 dist/image.ext4 -o dist/image.ext4.zst
scripts/plugin-sign.sh hash dist/image.ext4.zst
# compression = "zstd"
# sha256 = "…"            the decompressed image (what is installed)
# size = 5368709120
# download_sha256 = "…"   the .zst file you serve
# download_size = 1288490188
```

flintvm checks the download against `download_sha256`/`download_size` before
decompressing anything, stops decompressing at `size`, and installs only a
result matching `sha256`. Ship an image you didn't change under the same
`sha256` and users who have the previous release don't download it again.

**Files** (flintvm 0.3.8+). `kind = "file"` ships bytes flintvm only checks <!-- set-version: keep -->
by size and SHA-256 (no Mach-O or ext4 check): a Linux binary your service
copies into guests, a data bundle. It is installed read-only (`mode`, default
`0400`; set an execute bit only if something on this Mac runs it, and the
plan will say so) and never run by flintvm; services find it through
`${artifact.ID}` in their args, env or config files. Compression works for
files and executables too.

Manifests using any of these need `min_flintvm = "0.3.8"` (`plugin sign` and <!-- set-version: keep -->
`check` refuse less). flintvm 0.3.7 and older refuse them while reading the <!-- set-version: keep -->
manifest, before downloading anything (`manifest_invalid` naming the
unknown field); 0.3.8 and later check `min_flintvm` first, so later <!-- set-version: keep -->
additions are refused with "needs flintvm X or newer".

### 3. Write `plugin.toml`

A minimal plugin with one agent
([full example](../tests/fixtures/plugins/hello-agent/plugin.toml)):

```toml
schema = 1
name = "acme-agent"                 # [a-z][a-z0-9-]{0,31}
version = "1.0.0"                   # semver, shown to users
release = 1                         # increase on EVERY published change
min_flintvm = "0.3.11"
plugin_api = 1
description = "Keep this Mac in sync with Acme"   # display only, ≤280 chars

[publisher]
id = "com.acme"                     # reverse DNS
website = "https://acme.example"
minisign_key = "RW…"                # written by `flintvm plugin sign`
team_id = "ABCDE12345"              # Apple Developer Team ID

[[artifacts]]
id = "agent"
kind = "executable"                 # or "guest-ext4", "file"
target = "aarch64-apple-darwin"     # "aarch64-unknown-linux" for guest-ext4
url = "https://acme.example/flintvm/1.0.0/acme-agent"
sha256 = "…"
size = 1234567                      # optional; enforced when present

[[artifacts]]                       # compressed: see "Compressed artifacts"
id = "image"
kind = "guest-ext4"
target = "aarch64-unknown-linux"
url = "https://acme.example/flintvm/1.0.0/image.ext4.zst"
compression = "zstd"                # the URL serves a zstd stream
sha256 = "…"                        # the decompressed image
size = 5368709120                   #   (required with compression)
download_sha256 = "…"               # the .zst file as served
download_size = 1288490188

[[artifacts]]                       # bytes only: see "Files"
id = "guest-helper"
kind = "file"                       # bytes only: no type check, never run here
target = "aarch64-unknown-linux-musl"
url = "https://acme.example/flintvm/1.0.0/guest-helper"
sha256 = "…"
size = 812345
mode = "0444"                       # default 0400; read/execute bits only

[[services]]
id = "agent"
artifact = "agent"
args = ["run", "--state", "${state}"]
env = { ACME_LOG = "info" }
restart = "on-failure"              # or "always"
throttle_seconds = 10
health = { kind = "report", expect = "ready", timeout_seconds = 15 }
```

The hatchway-shaped fixture
([tests/fixtures/plugins/hatchway/plugin.toml](../tests/fixtures/plugins/hatchway/plugin.toml))
uses every table. The rules:

| Table | Fields and rules |
|---|---|
| top level | `schema = 1`, `name`, `version`, `release` (≥1), `min_flintvm`, `plugin_api = 1`, `description` |
| `[publisher]` | `id`, `website` (https), `minisign_key`, `team_id` |
| `[[artifacts]]` | `id`, `kind` (`executable`, `guest-ext4`, `file`), `target`, `url` (https, no userinfo/fragment/`..`), `sha256` (64 lowercase hex) and optional `size` of the installed file. Optional `compression = "zstd"` with `download_sha256` and `download_size` (the compressed file as served; `size` is then required). `kind = "file"`: any `target` (`[a-z0-9._-]`, e.g. `aarch64-unknown-linux-musl`), optional `mode` (`0400` default; read and execute bits only: an executable bit makes it runnable on this Mac and the plan says so); a file is never a service or login program. Compression, `file` and `${artifact.ID}` need `min_flintvm = "0.3.8"`. At most 16 | <!-- set-version: keep -->
| `[config.KEY]` | KEY is `[a-z][a-z0-9_]{0,31}`. `type = "slug"` (`default` or `default_from = "local-hostname"`, `max_length` ≤63), `"integer"` (`min`, `max`, `default`) or `"enum"` (`values`, `default`). Users change them with `--set` |
| `[auth]` | `kind = "delegated-device-v1"`, `artifact`, `login_args`, `revoke_args`, `origin` (bare https origin, also listed in `host_outbound`), `scopes`, `timeout_seconds` (30-1800), `outputs` (`slug` or `sha256-list`) |
| `[[credentials]]` | `id`, `writer` (`"auth"` or a service), `readers` (services; `[]` means stored only) |
| `[permissions]` | `host_outbound` (`host:port`), `inbound` (`127.0.0.1:PORT` only), `reports`, `remote_config`, `reload` (services) |
| `[flintvmd]` | `service`, `scope = "owned"`, `operations` (closed list, see below), `events`, `guest_vsock_ports` (never 5252), `guest_tcp_ports`, `forward` (`127.0.0.1:auto\|PORT:GUEST`), `max_vms` (1-64), `max_cpus_per_vm` (1-16), `max_total_mem_mib` (128-1048576), optional `max_disk_gib` (1-4096: the largest disk a create may ask for), each an integer or `"${config.KEY}"` (see References), optional `host_ports` (up to 16 TCP ports on the Mac's loopback that boxes may reach as `10.0.2.2:PORT`), `images` (guest-ext4 artifact IDs), `egress` (`none`, `dev`, `llm`, and from 0.3.9 `full`: the whole internet, not the LAN or this Mac, a consented grant that covers the others; see "VMs a plugin manages"), optional `[flintvmd.defaults]` (`image`, `egress`, `env`, `disk_gib`: the disk size for creates that don't say; without `max_disk_gib` it is also the cap) | <!-- set-version: keep -->
| `[[files]]` | `path` under `config/` (no `..`, hidden or empty segments), `format` (`toml` or `json`), `mode` (`0600` default; no execute or group/other write), `data` (a table; flintvm serializes it) |
| `[[services]]` | `id`, `artifact` (an executable), `after`, `args` (≤64), `env` (≤32 uppercase keys), `restart`, `throttle_seconds`, `health` |
| `[upgrade]` | `strategy` (`drain-and-replace` or `stop-and-replace`), `drain_seconds`, `retain_previous` (0-3), `state_schema` |
| `[uninstall]` | `revoke` (needs `auth.revoke_args`), `retain` (paths under `state/`, `config/` or `logs/`) |

flintvmd operations: `health`, `vm.list`, `vm.inspect`, `vm.create`,
`vm.start`, `vm.stop`, `vm.remove`, `vm.logs`, `vm.exec`, `vm.files.read`,
`vm.files.write`, `snapshot.list`, `snapshot.create`, `snapshot.remove`,
`vm.fork`, `guest.connect`, `guest.tcp`, `events.read`. Events: `vm.created`,
`vm.ready`, `vm.stopped`, `vm.removed`, `vm.error`.

**References.** Strings may use `${run}` (socket directory), `${state}`,
`${config_dir}`, `${config.KEY}` and `${artifact.ID}` (the installed path of
an artifact, e.g. a Linux binary your service copies into guests; flintvm
0.3.8+). `${auth.OUTPUT}` is allowed only in <!-- set-version: keep -->
`[[files]]` data, never in argv, env, paths or grants. A value that is
exactly one reference keeps its type (`max_vms = "${config.max_boxes}"` is an
integer); embedded references are text. `max_vms`, `max_cpus_per_vm`,
`max_total_mem_mib` and `max_disk_gib` may each be `"${config.KEY}"` naming
an integer setting whose `min` and `max` lie within what that limit allows
(1-64, 1-16, 128-1048576 and 1-4096), so users can choose a limit with
`--set` or `plugin set` and raising it is a new grant they consent to. There is no shell, no `$HOME`, no
environment lookup and no nesting.

**Never allowed:** unknown fields, IDs outside `[a-z][a-z0-9-]`, non-ASCII
hostnames (use punycode), control or invisible characters in anything that
reaches argv, env or files, env keys such as `PATH`, `HOME`, `DYLD_*`,
`LD_*`, `FLINTVM_*` or `*_SOCKET`, files outside `config/`, non-loopback
listeners or forwards, raw access to the guest agent port, guest access to
the LAN or to this Mac beyond declared `host_ports` (even with `full`
egress), custom egress allowlists, install hooks.

Check it locally before signing:

```sh
scripts/plugin-sign.sh check plugin.toml
```

### 4. Sign and publish

```sh
flintvm plugin sign plugin.toml
```

It sets `[publisher].minisign_key` to your key (with the key ID as a comment
on that line; nothing else in the file changes), signs the exact final
bytes, checks them the way `flintvm plugin install` will, and writes
`plugin.toml` and `plugin.toml.minisig`, which it reads back and verifies
again. Sign again after every edit.

**The index** (its owner only). `flintvm plugin index add NAME URL [--index
index.toml]` fetches and verifies the manifest at `URL`, adds or updates the
entry with that manifest's release as `min_release`, bumps the index version
and expiry (`--days`, default 90) and signs with the index key, made in the
Keychain the same way (account `index`; `flintvm plugin index key` prints it,
`--export-secret-key` backs it up). A new entry is pinned to the manifest's
own key (shown for review; `--publisher-key` to pin it explicitly); an
existing entry refuses a different key. `flintvm plugin index show FILE`
prints the entries and checks the signature; without `FILE` it shows the
live flintvm index.

Serve `plugin.toml` and `plugin.toml.minisig` side by side at a stable HTTPS
URL, and every artifact at its exact `url`. **Redirects are refused** (for
example GitHub release download links, which redirect to another host); use
URLs that answer 200 directly. Bodies are hashed as served, so do not
compress them on the fly.

Every change, even a typo fix, needs a higher `release`. flintvm refuses a
lower release than the installed one and refuses a different manifest with
the same release.

### 5. Test against a local server

Serve your release from loopback with a throwaway certificate, without
changing your manifest URLs. Everything goes in a temporary directory:

```sh
tmp=$(mktemp -d)
flintvm plugin sign plugin.toml                            # your real key, or a throwaway publisher ID (--publisher test.example)
flintvm plugin sign --print-public-key --publisher com.acme > "$tmp/acme.pub"
scripts/plugin-sign.sh tls "$tmp/tls" acme.example        # throwaway CA + leaf for acme.example
# serve plugin.toml, plugin.toml.minisig and the artifacts on 127.0.0.1:8443
# with $tmp/tls/server.pem and $tmp/tls/server.key, then:
export FLINTVM_PLUGIN_CA_FILE="$tmp/tls/ca.pem"                 # trust only this CA
export FLINTVM_PLUGIN_RESOLVE=acme.example:443=127.0.0.1:8443   # connect here for acme.example
flintvm plugin install https://acme.example/flintvm/plugin.toml --publisher-key "$tmp/acme.pub" --plan
rm -rf "$tmp"
```

flintvm prints a note whenever these variables are set. The repository's
fixture plugins run the same way, with keys and certificates generated for
each run and deleted afterwards:

```sh
scripts/plugin-serve.sh --timeout 300     # prints the exports; stops by itself
```

### 6. Short names

To be installable as `flintvm plugin install NAME`, a plugin needs an entry
in the flintvm index (`https://flint.hatchway.run/plugins/index.toml`):
name, manifest URL, publisher key and a `min_release` the index operator
raises when a release must not be replayed. The index is signed, versioned
and expires; the project owner operates it.

**Getting listed.** Publish your signed manifest at its stable HTTPS URL
first (steps 1-5) and check that `flintvm plugin install URL --publisher-key
RW… --plan` works from a clean Mac. Then open an issue on
[github.com/codyde/flintvm](https://github.com/codyde/flintvm) with the name
you want, the manifest URL and your publisher key, and how to reach you.
The owner reviews it and runs `flintvm plugin index add NAME URL`, which
verifies your manifest and pins your key; names are first come, first
served and must not imitate another publisher's. Later releases need no
index change, unless one must not be replayed (ask for a new
`min_release`). A new publisher key means a new entry, reviewed again.

The format is in [tests/fixtures/plugins/index.toml](../tests/fixtures/plugins/index.toml).

### 7. Running under flintvm: the plugin channel

Every program flintvm starts (services and the login/revoke program) gets a
**clean environment** (fixed `PATH`, `HOME`, `LANG`, plus the manifest's
`env`) and **one inherited, connected Unix socket** whose descriptor number is
in `FLINTVM_PLUGIN_FD`. Both directions carry the same frames: a
big-endian `u32` length, then that many bytes of JSON, at most 64 KiB.

```text
→ {"op":"get","credential":C}             ← {"op":"value","credential":C,"value":V}
→ {"op":"put","credential":C,"value":V}   ← {"op":"put_ok","credential":C}
→ {"op":"delete","credential":C}          ← {"op":"delete_ok","credential":C,"existed":true}
                                          ← or {"op":"error","code":E,"message":M}
→ {"op":"report","status":S[,"detail":D]} (one-way: never answered)
```

* Requests get exactly one answer each, in order; reports are never answered.
* The `[[credentials]]` table is enforced: a **reader** may `get`; the
  **writer** may `put`, `delete` and `get` back what it wrote (to roll back).
  Codes: `not_found`, `denied`, `keychain_locked`, `keychain_failed`,
  `protocol`.
* The manifest's `[flintvmd].service` may also ask for a daemon connection:

  ```text
  → {"op":"daemon"}
  ← {"op":"daemon_ok","api":1,"images":{"runner":"sha256:<digest>"}}  + one connected socket (SCM_RIGHTS)
  ← {"op":"error","code":"denied"|"daemon_unavailable","message":M}
  ```

  The descriptor arrives with the frame's first bytes (`recvmsg`). It is
  already authenticated to the restricted listener
  ([PROTOCOL.md §6](PROTOCOL.md#6-restricted-listener-for-plugins-milestone-3)):
  speak HTTP/1.1 on it for one request (`Connection: close`) or one upgrade,
  then ask again. `images` are the digests flintvmd registered for you; check
  your pinned one. Any other service gets `denied`. Connections close when
  the plugin is removed, logged out or upgraded.
* `report` drives health: install, upgrade and `status` wait for the status
  your manifest's `health.expect` names (`ready`, `connected`, …). Report
  `degraded`/`hub-offline`/`error` when things go wrong; `heartbeat` refreshes
  the last-seen time.
* Never print secret values: flintvm replaces any value that crossed the
  channel with `[redacted]` in your logs, but only those it knows.
* The launcher stays your parent: it forwards SIGTERM, records exit codes, and
  stops restarting after five starts in two minutes (`crash-loop`). Exit 0
  means "don't restart" for `restart = "on-failure"`.

This is the contract hatchway's programs are written to (its
`packaging/flintvm-plugin/CONTRACT.md` records the same frames).

### 8. The login hook

`[auth]` names a program and `login_args`/`revoke_args`. flintvm runs it on
the same channel (with `FLINTVM_PLUGIN_FD`; programs should fall back to
stdin/stdout when it is absent) and its stdout/stderr go to
`logs/auth.log`:

```text
login:  → {"op":"login","protocol":1,"installation":"i_…","config":{…your settings…}}
        ← {"op":"get","credential":"<id>"}            resume: an earlier attempt's secret?
        ← {"op":"verify","uri":"https://…","code":"ABCD-EFGH","expires_in":600}
        ← {"op":"put","credential":"<id>","value":"…"}   → {"op":"put_ok","credential":"<id>"}
        ← {"op":"enrolled","outputs":{"label":"…","pins":["sha256:…"]}}
revoke: → {"op":"revoke","protocol":1,"installation":"i_…","outputs":{…}}
        ← {"op":"get","credential":"<id>"} → value     ← {"op":"revoked","label":"…","already":false}
failure ← {"op":"error","code":"…","message":"…","hint":"…"}, then exit 1
```

* `verify.uri` must be on `[auth].origin`; flintvm shows the code and opens
  the browser, never your program. One `verify` per login.
* `put` a secret before telling your server about it, and `get` it first on
  login: the **installation ID is stable across resumes**, so a resumed
  install should reuse its stored identity and enrol idempotently. That is
  what keeps "one remote record" true when an install is killed.
* `outputs` are public, typed by `[auth].outputs` (`slug` or `sha256-list`),
  and fill `${auth.*}` in `[[files]]`.
* Exit 0 after `enrolled`/`revoked`, 1 after `error`.

The repository's fake publisher (`hello-agent` in
`crates/flintvm-plugin/src/fixtures/hello_agent.rs`) is a complete, small
example of both roles.

### 9. End to end on a Mac

`tests/plugin-acceptance-mac.sh` runs a whole plugin on an Apple-silicon
Mac against a mock of your hub: real launchd, the launcher, the restricted
listener and real VMs. It renders and signs your manifest template under a
test name, serves it over HTTPS with a throwaway CA, installs with one
device approval, creates a box through your flintvmd client, SSHes in over
`guest.tcp` 22, pushes config, upgrades, forces a bad release (it must roll
back), boots every job out and back in as at login, restarts flintvmd,
removes the plugin with the hub down and checks the revoke completes when it
returns. It prints timings and leaves nothing behind. hatchway's programs
are the reference (`HATCHWAY_DIR`; see the script's header).

## What is not here yet

Milestone 5 adds Developer ID/notarization checks, revocation feeds and
publisher-side health probes.
Key rotation is not supported yet: a changed publisher key is refused
(`key_changed`); remove and reinstall to trust a new key.
