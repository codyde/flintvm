# Security notes

Short, living notes on flintvm's security-relevant behaviour. Keep this current
when a feature changes what the VMM or the guest can reach.

## VMM sandbox (Seatbelt)

`flintvm-vmm` applies a self-imposed Seatbelt profile before guest code runs
(`crates/sandbox`). By default it:

* denies `network-outbound` and `network-inbound` — the VMM opens no IP sockets;
* denies `process-exec*` and `process-fork` — a compromised VMM cannot spawn
  helpers;
* denies `file-write*` except the VM-state store, the temp dir and the vsock
  socket's parent, plus any `--console-log` parent;
* denies reads of host secrets (`~/.ssh`, keychains, `~/.aws`, `~/.gnupg`) with
  a rule that wins over any allow;
* in every network mode, allows connecting only to the VM's own Unix sockets
  and those of its named network;
* denies replacing the files that `flintvmd` or the VM's next start open by name
  (disk, `console.log`, `vmm.log`, `pid`, `net.json`). Both also refuse to open
  them through a symlink or a hard link.

`--no-sandbox` disables all of it and is logged loudly; it exists for debugging.

## `--net user`: the one exception, on purpose

The in-process userspace NAT gateway is how flintvm gets outbound networking with
zero setup (no root, no root daemon; see `docs/NETWORKING.md`). It needs host
sockets, so when `--net user` is selected the profile **omits the network
denies** and allows `network-outbound network-inbound network-bind` instead.

Consequences, stated plainly:

* **A compromised VMM in this mode can reach anything the host can reach over
  IP** (Unix sockets stay restricted, see above) — exactly like a compromised qemu+slirp or gvproxy. The guest already has that
  reach by design, so the sandbox no longer adds a boundary *for network
  traffic* in this mode.
* SBPL does not let a later allow override the filtered network deny (verified
  on macOS 27 with `sandbox-exec`), so the deny is omitted rather than
  overridden. Do not "fix" this by adding an allow after the deny; it silently
  does nothing.
* The rest of the profile (files, exec, secrets) is unchanged.
* `FLINTVM_SANDBOX_DEBUG=1` prints the generated profile.

Modes without userspace networking keep the network denies.

**TODO (post-MVP): out-of-process gateway.** Move `flint-net` into a separate
`flint-net` helper process (or a per-VM sidecar) so the VMM's own Seatbelt
profile can keep the network deny. The helper would own the host sockets and
talk frames to the VMM over a unix socket, i.e. the same trust split as
socket_vmnet without the root requirement. Costs: process lifecycle, signing,
cleanup, and an extra copy per frame. The `flint-net` crate is already
device-agnostic (`NetStack` + a frame channel), so this is mostly plumbing.

## Port forwarding

`--port HOST:GUEST` binds **127.0.0.1 by default**. `0.0.0.0:HOST:GUEST` exposes
the guest to every host interface — anyone who can reach the host port reaches
the guest service. There is no authentication or IP filtering; the guest service
is the security boundary.

Host-mediated VM-to-VM access uses this same path: a VM connects to its gateway
alias `10.0.2.2:<published HOST port>`, which is the host's loopback, and the
flintvmd forwarder connects to the target guest's `127.0.0.1:<GUEST port>` over the
agent vsock. A VM's egress policy decides whether it may use `10.0.2.2`: the
default (`full,host:none`) and the presets do not allow it, `host:PORT` allows
one port, and plain `full` allows all of them. An unpublished guest
service has no inbound path. A plain `--net none` VM has **no network device at
all**, so it cannot dial host ports (host→guest published forwards still work
over the agent vsock). Forked VMs start without forwards. See
`docs/NETWORKING.md`.

## Named networks (`--network`)

Named networks are explicit trust groups of VMs on the same Mac user:

* `flintvmd` owns the network records, `10.89.N.0/24` subnets, per-VM overlay IPs
  (`10.89.N.x`), alias uniqueness and the live running-member directory. It
  writes `vm_dir/net.json` (`--net-config`) before start/restore and pushes
  `{"op":"net_directory","members":[...]}` over the VMM control socket (0600-ish
  per-user sockets under `FLINTVM_RUN_DIR`, mode 0700) as members join/leave.
* Each VMM's `flint-net` gateway keeps the guest NIC on its private
  `10.0.2.15/24` and maps `10.89.0.0/16` destinations itself. Only names/aliases
  and IPs of live members of **its own** network resolve/connect; any other
  `10.89.0.0/16` destination is refused before egress policy (TCP RST, UDP ICMP
  prohibited, audit `isolated: ...`). VMs with no network are isolated the same
  way. Two VMs on different networks cannot reach each other by name or raw
  overlay IP. Names on other networks are not in the directory and never resolve
  locally (in `full` mode an unknown name may still go to host DNS as a normal
  external lookup, which will not produce another network's overlay IP unless
  host DNS itself has an entry).
* **Egress policy boundary:** same-network peers are allowed even if the VM's
  egress policy is `none` (`--net none --network NAME`) or an `allow:<...>`
  allowlist. All non-peer traffic (internet, host loopback, LAN, other overlay
  addresses) still obeys the policy. This is documented and intentional:
  joining a network grants access to that network's members; keep untrusted
  workloads off a shared network. A VM launched with plain `--net none` and no
  `--network` has **no network device at all** (no `eth0`), which is a stronger
  boundary than a userspace NIC with policy `none`; live `flintvm net policy NAME
  none` / JSON `{"mode":"none"}` blocks egress on an existing userspace NIC.
* **Data path and trust:** TCP is a direct host AF_UNIX stream from the source
  VMM to the target VMM's `peer.sock` (JSON handshake carrying source/destination
  overlay IP:port; target checks source is a live member of its network and
  destination is itself); UDP is a framed AF_UNIX datagram to the target's
  `udp.sock` (source validated against the target's directory; max 1472-byte
  payload due to guest MTU/no fragmentation and macOS's 2048-byte unix-dgram
  default). No `flintvmd` data-plane relay, no host IP sockets, no root. The
  sockets of a network's VMs are in one directory (`net-N/VM/` in the 0700 run
  directory), and the Seatbelt profile lets a VMM connect to that directory and
  to the VM's own sockets, not to those of other networks, of `flintvmd` or of
  other programs. There is no TLS/auth/encryption
  within a network; local same-user processes can spoof a peer's overlay source
  IP in the handshake, which is inside the existing same-user threat boundary
  (same user can already use the API socket or snapshots).
* **DNS:** peer names/aliases are answered locally with `A` records (TTL 5s) and
  win over host DNS; the VM's own name resolves to `127.0.0.1`. This bypasses
  host-resolver filtering for those local names by design; unknown names still
  go through the egress policy/allowlist.
* **Forks/restores:** the guest keeps its private `10.0.2.15` local address; the
  overlay identity lives in flintvmd + per-VM `net.json`, so a restored clone gets
  its own overlay IP/name and a fresh gateway stack (old connections reset; no
  guest IP reconfiguration needed). Existing `sync` updates the hostname/clock
  and reseeds the CRNG.

## Guest networking details

* The guest's subnet (`10.0.2.0/24`) is private to its VMM; nothing is bridged.
* DNS from the guest is forwarded in plaintext UDP/TCP to the host resolver
  (except named-network peer names answered locally). A host that only offers
  DNS-over-HTTPS will not resolve external names for the guest.
* mDNS/SSDP and other multicast/broadcast traffic is not forwarded.
* ICMP echo is answered by the gateway, not the real destination (synthetic).
  For named-network peers this means ping does not test the peer's stack.

## Workspace secrets and snapshots

Workspace secrets (`--secret`, `workspace secrets set`) are stored by flintvmd in
a `0600` JSON file outside the VM disk and sent to the guest agent over vsock.
The agent keeps them in its in-process map (used as default env for future
execs) and mirrors them as `0600` files under `/run/secrets` (tmpfs).

Before a memory snapshot — explicit `snapshot`, `workspace fork` (which takes
an internal snapshot) or a warm `workspace stop` — flintvmd sends an empty secret
set and then queries the agent with the additive `secrets_status` op. The
snapshot proceeds only when the agent acknowledges the clear **and**
`secrets_status` reports zero entries in both the map and `/run/secrets`. If
the agent is unreachable, rejects the clear, lacks `secrets_status`, or reports
leftovers, the operation fails with `secrets_not_cleared` and no snapshot is
written. `--allow-secrets-in-snapshot` explicitly overrides this (emits a
`snapshot.warning` event and logs a warning); the resulting snapshot must be
treated as secret-bearing. After a successful snapshot flintvmd re-injects the
map into the live workspace.

This is not full memory sanitisation. Scrub removes only the agent-managed
map and the `/run/secrets` files; it does **not** remove:

* secrets in the environment, argv, heap/stack or child processes of any
  process already running (or that ran earlier with a secret);
* copies written to files or shell history elsewhere in the guest;
* freed heap pages, page cache or other residual bytes of the secret in guest
  RAM that the snapshot copies verbatim.

Fork clones start with the managed secrets cleared by default
(`--keep-secrets` re-injects them from the `0600` file). Snapshots and VM memory
images are plaintext at rest; protect the flintvm data directory. A fork with
`flint.secrets=keep` is treated as secret-bearing for scrub checks even if the
source secret file is later removed.

## Snapshot restore and fork RNG guarantees

Restoring a VM from a memory snapshot resumes the kernel's CRNG state verbatim;
without help, sibling clones would produce identical `getrandom(2)` /
`/dev/urandom` output (identical keys, nonces and session tokens). flintvm uses
three overlapping mechanisms:

1. **VMGenID (first, before guest code executes).** The VMM maps a 16-byte
   generation ID page and exposes it as `microsoft,vmgenid` with an edge SPI.
   On every restore the VMM writes 16 fresh bytes from host `getentropy(2)` and
   pulses the SPI in the pre-resume post-restore hook (before any vCPU runs).
   Linux's `vmgenid` driver handles the interrupt as the vCPU resumes, adds the
   ID via `add_vmfork_randomness()` and forces `crng_reseed()` before returning
   to userspace.
2. **VMM raw push (port 9000).** The VMM sends a fresh 32-byte host seed to the
   agent's reseed listener (`VMID` frame) and logs a confirmed push only after
   the agent acks `OK`; the agent applies `RNDADDENTROPY` and `RNDRESEEDCRNG`.
3. **Daemon `sync` (authoritative host entropy).** After restore, flintvmd sends
   `sync` with 64 fresh host bytes (plus hostname/secrets/hook/env). The agent
   credits the bytes and forces `RNDRESEEDCRNG`; it replies `synced` only after
   both ioctls and any post-restore hook succeed. When the agent advertises
   `rng-reseed` the VM is recorded as `rng_reseed: "confirmed"`.

**Old-image policy.** Images built before the reseed change bake an older
`/sbin/flint-agent` with no `rng-reseed` feature and no port-9000 listener.
The kernel VMGenID path still runs: the VMM writes a fresh random 128-bit
generation ID per clone and pulses the edge SPI before vCPUs resume, and Linux
`add_vmfork_randomness()` force-reseeds the CRNG. Measured on the M1 Pro with
an old agent (only vice the VMM port-9000 push failing and old-agent sync
doing no `RNDRESEEDCRNG`): 20 repetitions × 8 clones produced 16/16 unique
`getrandom(2)` + `/dev/urandom` outputs every repetition. Therefore, by
default old agents are allowed to fork/restore in **VMGenID-only** mode with a
one-line warning (`clone RNG reseeded by kernel VMGenID only; rebuild the image
(flintvm pull IMAGE --refresh) for host-entropy reseed`), and the clone/VM
reports `rng_reseed: "vmgenid-only"` in `inspect --json`/`ls --json`/fork
JSON. Set `FLINTVM_STRICT_RESEED=1` (or `{"strict_reseed": true}` in
`~/.flintvm/config.json` / `flintvm daemon config set strict_reseed true`) to keep
the old fail-closed policy and reject old agents with a
`flintvm pull IMAGE --refresh` hint. Either way, `--on-fork` requires the
`on-fork` feature and `--env` requires `fork-env`; a request the old agent
cannot satisfy fails closed with the rebuild hint. `--no-reseed` on
`flintvm-vmm` only disables mechanism 2 for debugging/benchmarks; VMGenID and
flintvmd's `sync` remain active.

Why `RNDADDENTROPY` alone was insufficient: once the CRNG is ready,
`credit_init_bits()` is a no-op, so newly mixed bytes do not change CRNG output
until a later periodic reseed (up to minutes). The explicit `RNDRESEEDCRNG`
ioctl is what makes the new entropy take effect immediately.

Residual risk: a restored process that was already inside a kernel path when
the snapshot was taken could observe RNG output between vCPU resume and
flintvmd's userspace `sync`; VMGenID's in-kernel reseed is the first line of
defense and runs at interrupt delivery on resume, and the VMM's agent push
races to add secret host entropy as soon as the agent thread is scheduled.
Workloads requiring strict handoff should still avoid restoring mid-key-
generation processes or restart RNG-dependent services via `--on-fork` after
the clone is ready.

Post-restore hooks and overrides: `--on-fork` and `--env` are daemon inputs
from the local user (like `--secret`); `/run/flint/env` is mode 0644 tmpfs and
must not contain secrets. Hook failure fails the restore/fork closed.

## Plugins and the restricted listener

A plugin that declares `[flintvmd]` reaches flintvmd only through
`flintvmd-plugins.sock` with a capability its launcher minted
([PROTOCOL.md §6](PROTOCOL.md#6-restricted-listener-for-plugins-milestone-3)).
What that gives:

- **Namespaces.** A plugin sees, changes and streams only VMs, snapshots and
  images stamped with its installation (`flint.owner`). Another
  installation's objects and your local VMs and workspaces look exactly like
  keys that don't exist, by ID, prefix, name, label filter or snapshot chain.
- **No host reach through the daemon.** No host kernel/rootfs paths, host
  mounts, named networks, image imports, `full` or custom egress, raw agent
  vsock 5252, non-loopback or undeclared port forwards, or VMM logs. Guest TCP
  is mediated by the daemon, to declared ports only.
- **Daemon-enforced quotas** and manifest-declared operations and events;
  everything else is 403/404.
- **Revocation.** `plugin rm`, `auth logout`, upgrade and failed installs
  revoke the installation's sessions; open connections, upgraded streams and
  event subscriptions close. Sessions expire after at most an hour.

Offline removal keeps exactly what the remote revoke needs, under
`~/.flintvm/plugins/.revoke/<installation>/` (0700): the verified manifest,
a copy of the revoke program (its SHA-256 is checked against the signed
manifest before every retry) and the Keychain items the login program
wrote. Everything else is deleted at once; those go when the revoke
completes or with `flintvm plugin rm NAME --abandon-revoke`.

Cross-store import (`flintvm plugin adopt NAME --from-data-dir DIR`) is a
main-socket operation for the local user: it reads another of your flint
stores and copies files out of it, never anything outside that store's VM,
image and kernel paths, and refuses while that store's daemon or VMs run.

What it does not give: **plugin programs run as you, with your UID, outside
any sandbox.** A malicious plugin binary doesn't need the restricted listener:
it can connect to `flintvmd.sock` (mode 0600, your UID), read
`~/.flintvm`, or ptrace your processes like any app you install. The
restricted listener stops a well-behaved or compromised-through-its-API
plugin (a hosted control plane, a bad request, a confused deputy) from
reaching beyond its grants; it is not a boundary against native code you
chose to install. Trust a plugin's publisher as you would trust an app's.
The `flint.owner` label and `plugin.` names are reserved on the main API so
local tools can't accidentally put objects into a plugin's namespace;
`flintvm plugin adopt` is the explicit way to do it.

## Reporting

See the repository `LICENSE`/`NOTICE` for provenance. Security issues should go
to the maintainers privately rather than a public issue.
