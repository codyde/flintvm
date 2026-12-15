# Security notes

Short, living notes on flint's security-relevant behaviour. Keep this current
when a feature changes what the VMM or the guest can reach.

## VMM sandbox (Seatbelt)

`flint-vmm` applies a self-imposed Seatbelt profile before guest code runs
(`crates/sandbox`). By default it:

* denies `network-outbound` and `network-inbound` — the VMM opens no IP sockets;
* denies `process-exec*` and `process-fork` — a compromised VMM cannot spawn
  helpers;
* denies `file-write*` except the VM-state store, the temp dir and the vsock
  socket's parent, plus any `--console-log` parent;
* denies reads of host secrets (`~/.ssh`, keychains, `~/.aws`, `~/.gnupg`) with
  a rule that wins over any allow.

`--no-sandbox` disables all of it and is logged loudly; it exists for debugging.

## `--net user`: the one exception, on purpose

The in-process userspace NAT gateway is how flint gets outbound networking with
zero setup (no root, no root daemon; see `docs/NETWORKING.md`). It needs host
sockets, so when `--net user` is selected the profile **omits the network
denies** and allows `network-outbound network-inbound network-bind` instead.

Consequences, stated plainly:

* **A compromised VMM in this mode can reach anything the host can reach** —
  exactly like a compromised qemu+slirp or gvproxy. The guest already has that
  reach by design, so the sandbox no longer adds a boundary *for network
  traffic* in this mode.
* SBPL does not let a later allow override the filtered network deny (verified
  on macOS 27 with `sandbox-exec`), so the deny is omitted rather than
  overridden. Do not "fix" this by adding an allow after the deny; it silently
  does nothing.
* The rest of the profile (files, exec, secrets) is unchanged.
* `FLINT_SANDBOX_DEBUG=1` prints the generated profile.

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
flintd forwarder connects to the target guest's `127.0.0.1:<GUEST port>` over the
agent vsock. Any VM with a userspace NIC can reach any published port on the
host (subject to that VM's egress policy for `10.0.2.2`); an unpublished guest
service has no inbound path. A plain `--net none` VM has **no network device at
all**, so it cannot dial host ports (host→guest published forwards still work
over the agent vsock). Forked VMs start without forwards. See
`docs/NETWORKING.md`.

## Named networks (`--network`)

Named networks are explicit trust groups of VMs on the same Mac user:

* `flintd` owns the network records, `10.89.N.0/24` subnets, per-VM overlay IPs
  (`10.89.N.x`), alias uniqueness and the live running-member directory. It
  writes `vm_dir/net.json` (`--net-config`) before start/restore and pushes
  `{"op":"net_directory","members":[...]}` over the VMM control socket (0600-ish
  per-user sockets under `FLINT_RUN_DIR`, mode 0700) as members join/leave.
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
  boundary than a userspace NIC with policy `none`; live `flint net policy NAME
  none` / JSON `{"mode":"none"}` blocks egress on an existing userspace NIC.
* **Data path and trust:** TCP is a direct host AF_UNIX stream from the source
  VMM to the target VMM's `peer.sock` (JSON handshake carrying source/destination
  overlay IP:port; target checks source is a live member of its network and
  destination is itself); UDP is a framed AF_UNIX datagram to the target's
  `udp.sock` (source validated against the target's directory; max 1472-byte
  payload due to guest MTU/no fragmentation and macOS's 2048-byte unix-dgram
  default). No `flintd` data-plane relay, no host IP sockets, no root, no extra
  Seatbelt network permission (the `--net user` allow-network path already
  covers AF_UNIX in the 0700 run directory). There is no TLS/auth/encryption
  within a network; local same-user processes can spoof a peer's overlay source
  IP in the handshake, which is inside the existing same-user threat boundary
  (same user can already use the API socket or snapshots).
* **DNS:** peer names/aliases are answered locally with `A` records (TTL 5s) and
  win over host DNS; the VM's own name resolves to `127.0.0.1`. This bypasses
  host-resolver filtering for those local names by design; unknown names still
  go through the egress policy/allowlist.
* **Forks/restores:** the guest keeps its private `10.0.2.15` local address; the
  overlay identity lives in flintd + per-VM `net.json`, so a restored clone gets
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

Workspace secrets (`--secret`, `workspace secrets set`) are stored by flintd in
a `0600` JSON file outside the VM disk and sent to the guest agent over vsock.
The agent keeps them in its in-process map (used as default env for future
execs) and mirrors them as `0600` files under `/run/secrets` (tmpfs).

Before a memory snapshot — explicit `snapshot`, `workspace fork` (which takes
an internal snapshot) or a warm `workspace stop` — flintd sends an empty secret
set and then queries the agent with the additive `secrets_status` op. The
snapshot proceeds only when the agent acknowledges the clear **and**
`secrets_status` reports zero entries in both the map and `/run/secrets`. If
the agent is unreachable, rejects the clear, lacks `secrets_status`, or reports
leftovers, the operation fails with `secrets_not_cleared` and no snapshot is
written. `--allow-secrets-in-snapshot` explicitly overrides this (emits a
`snapshot.warning` event and logs a warning); the resulting snapshot must be
treated as secret-bearing. After a successful snapshot flintd re-injects the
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
images are plaintext at rest; protect the flint data directory. A fork with
`flint.secrets=keep` is treated as secret-bearing for scrub checks even if the
source secret file is later removed.

## Reporting

See the repository `LICENSE`/`NOTICE` for provenance. Security issues should go
to the maintainers privately rather than a public issue.
