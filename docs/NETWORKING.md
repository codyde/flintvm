# Guest networking

flintvm guests get outbound IPv4 networking — TCP, UDP, DNS, ICMP echo — and
host→guest port forwarding **with no sudo and no helper daemons**. Booting a VM
with `--net` is all it takes:

```
flintvm run alpine -- sh -c 'wget -qO- https://example.com | head -3'
flintvm run -p 8080:80 nginx        # host curl http://127.0.0.1:8080
```

Under the hood the per-VM `flintvm-vmm` process runs a small user-space NAT
gateway (`crates/flint-net`) in a thread next to the virtio-net device. This is
the same model as qemu's slirp and gvproxy/gvisor-tap-vsock: the guest sees a
normal Ethernet NIC, and the host sees ordinary sockets owned by the VMM
process.

Every VM's guest interface stays `10.0.2.15/24` on its own private synthetic
LAN. There are two ways to connect one VM to another:

* **Named networks** (preferred): join both VMs to the same network and talk by
  VM name (or `--alias`) over direct TCP/UDP — see [Named networks](#named-networks-vm-to-vm-by-name).
* **Through the host** (one VM publishes a port, and the other, created with
  `host:PORT` in its `--net`, dials `10.0.2.2:<host port>`) — see [Reaching one VM from another
  via the host](#reaching-one-vm-from-another-via-the-host).

## Reaching one VM from another via the host

This path needs no named network. Each guest's `10.0.2.2` is its gateway and
maps to the **host's loopback**, so a port published on the host is reachable
from a VM whose policy opens that port, as `10.0.2.2:<published host port>`:

```
# VM "db": publish guest port 5432 as host loopback port 15432
flintvm run -d --name db -p 15432:5432 postgres

# VM "web": the default policy plus that one port
flintvm run --net full,host:none,host:15432 -- sh -c 'nc -zv 10.0.2.2 15432'
```

`-p HOST:GUEST` binds `127.0.0.1:HOST` on the Mac by default and forwards to
`10.0.2.15:GUEST` through the resident guest-agent forwarder. `0.0.0.0:HOST:GUEST`
exposes it to the host's LAN (think twice). The guest-side target should listen
on `0.0.0.0` in the guest; the agent's `tcp_connect` connects to `127.0.0.1:GUEST`
inside that VM.

Properties and limits of the host-mediated path:

* **Works today, no name resolution.** The other VM dials `10.0.2.2` (or its own
  gateway address) and the published host port; it cannot use the VM name. If a
  port is not published, there is no inbound path.
* **Host port namespace is global.** Two VMs cannot publish the same host port
  at once (`flintvm` refuses the conflict). Forks start without forwards.
* **Traffic goes through the host.** The connection is guest → VMM gateway →
  host loopback → `flintvmd` forwarder → guest agent vsock → guest service, which
  adds a copy and two userspace round trips compared with a named network.
* **Egress policy applies to `10.0.2.2`.** The default, `full,host:none`, keeps
  it closed. `host:PORT` opens one port in any mode; plain `full`, or
  `10.0.2.2/32` in an allowlist, opens every service on the host's loopback. A
  wider range that covers the address does not. With policy
  `none` (for example `--net none --network NAME`, or `flintvm net policy NAME
  none`) guest→`10.0.2.2` is blocked, although host→guest published forwards
  still work. A VM booted with plain `--net none` (no `--network`) has **no
  network device at all**, so it cannot dial host ports or anything else;
  host→guest published forwards still work because they use the agent vsock.
  Named networks are the right tool when one VM must call another under an
  allowlist or `--net none --network NAME`.
* **Host-security note:** publishing a port opens it on the Mac's loopback
  (every local process/VM can reach it); `0.0.0.0:HOST:GUEST` opens it to the
  LAN. See [docs/SECURITY.md](SECURITY.md).

## Named networks: VM-to-VM by name

A named network is an explicit trust group of VMs. Create it once, attach VMs
with `--network NAME` (and optionally one or more DNS aliases), and running
members resolve each other by VM name or alias through the existing userspace
DNS at `10.0.2.3`:

```
flintvm network create app
flintvm network ls                            # NAME SUBNET VMS AGE

flintvm run -d --name db --network app --alias database postgres
flintvm run -d --name web --network app nginx
flintvm exec web -- psql -h database ...      # resolves db/database -> direct TCP
flintvm exec web -- nslookup db               # -> 10.89.1.2

# Workspaces and forks inherit/join network membership too
flintvm workspace create dev --network app --alias devbox
flintvm fork db -n 2 --name-prefix replica-   # joins app unless --network overrides
flintvm fork db --network other --alias standby   # move a fork to another network
```

* `flintvm network create NAME` allocates the next private overlay subnet
  `10.89.N.0/24` (`N = 1..254`); `rm NAME` refuses while any VM or snapshot still
  references it.
* `--network NAME` and repeatable `--alias NAME` are accepted by `run`, `fork`,
  `workspace create` and `workspace fork`. Aliases are lowercase VM-name syntax,
  unique within the network (against both VM names and other aliases); a VM's own
  name resolves to `127.0.0.1` inside itself. Forks inherit the snapshot's
  network by default, get a fresh overlay IP and their own name; `--alias` on a
  fork is single-clone only.
* **DNS:** each VM's gateway answers a query whose name/alias matches a running
  member of its own network with an `A` record (`TTL 5s`) and `NOERROR`/no
  answers for non-`A` types; local network names win over host DNS. Unknown names
  are handled by the normal egress policy/DNS filtering. Other networks' names
  are not in the directory, so they never resolve (or fall through to host DNS).
* **TCP and UDP:** the source gateway intercepts destinations in `10.89.0.0/16`.
  For a running same-network peer it opens a direct unix-socket connection to
  that peer VMM's `peer.sock` (TCP) or sends a framed unix datagram to its
  `udp.sock` (UDP) and the target VMM connects/delivers into its own guest with
  the peer's overlay IP/port preserved. There is no `flintvmd` relay and no host
  IP socket in the data path.
* **Isolation:** any `10.89.0.0/16` address that is not a live member of *this*
  VM's network is denied before the egress policy is consulted (TCP reset, UDP
  ICMP administratively prohibited, audited as `isolated: address is not a peer
  on this VM's network`). A VM with no `--network` is isolated the same way. Two
  VMs on different networks cannot reach each other by name or raw overlay IP.
* **Egress policy:** same-network peer traffic is **allowed even under
  `--net none --network NAME` or an `allow:<...>` allowlist** — attaching to a
  network is the explicit opt-in, and the network is a trust boundary. All
  non-peer traffic (internet, host `10.0.2.2`, other overlay addresses) still
  obeys the VM's `--net` policy; DNS for peer names is answered locally before
  policy filtering. `socket_vmnet` has no policy/directory engine and cannot be
  combined with `--network`. A plain `--net none` without `--network` boots
  with **no network device at all** (only loopback exists), so there is no NIC
  to route peers or anything else; `--net none --network NAME` is the case that
  keeps the userspace NIC with policy `none` for peer-only traffic. Live policy
  `none` (`flintvm net policy NAME none` / JSON `{"mode":"none"}`) likewise keeps
  an existing userspace NIC and blocks all egress.
* **Live membership:** flintvmd writes `vm_dir/net.json` (`--net-config`) before
  each start/restore and pushes the current running-member directory over the
  additive VMM control op `{"op":"net_directory","members":[...]}` whenever a VM
  starts, stops, exits or is removed. A stopped/removed VM's name stops resolving
  and its overlay IP is refused; a restarted VM keeps its persisted overlay IP,
  and forks/restarts receive the live directory at boot.

### Architecture and why this design

**Recommendation: flintd-owned directory + per-network overlay IPs, with a
direct VMM-to-VMM unix-socket data path.** Concretely:

* flintvmd is the control plane: network records (name, `10.89.N.0/24` subnet),
  VM membership/aliases, persisted overlay IPs, and the live member directory.
  It also owns the 10.89/16 address space so a VM cannot accidentally pick a
  conflicting IP; guests keep their slirp-compatible `10.0.2.15/24` + gateway
  `10.0.2.2` + DNS `10.0.2.3`, so existing images/init scripts need no changes.
* Each VMM's `flint-net` stack is the data plane: a local DNS responder for the
  directory, and a relay between its guest's smoltcp sockets and the peer VMM's
  unix sockets (`peer.sock` for TCP, `udp.sock` for UDP) under the per-user
  `FLINTVM_RUN_DIR` (0700). No root, no helper daemon, no TUN/TAP, no kernel
  extension; it fits inside the existing Seatbelt `--net user` profile.
* **Alternatives considered:**
  * *flintd-hosted virtual switch/router relaying every frame/stream*: one easy
    enforcement point, but every byte would take two extra UDS copies through
    the daemon and `flintvmd` would become the throughput bottleneck and a crash
    domain for all VM networking. We kept flintvmd control-plane-only.
  * *L2 bridge / real LAN addresses (vmnet.framework/socket_vmnet)*: needs root
    or a restricted Apple entitlement, contrary to the zero-setup rule.
  * *Per-guest interface IPs (`10.89.N.x` on `eth0`)*: makes fork/restore
    require guest network reconfiguration (and risks the clone waking with the
    parent's interface address). Keeping the guest IP private and placing the
    overlay IP in the gateway removes that problem; DNS gives peers a stable
    address without touching guest config.

### Restored clones, forks and snapshots

The "restored clone wakes with the parent's IP" problem is designed out:

* A VM's **guest NIC address is always `10.0.2.15/24`** in its own private
  VMM subnet; it is never shared on a wire with another VM. The VM's network
  identity (overlay IP `10.89.N.x`, name and aliases) lives in flintvmd's records
  and the per-VM `net.json`/directory, not in the guest.
* On fork/restore, `flintvmd` allocates a fresh overlay IP for the clone, writes a
  new `net.json`, starts a fresh `flint-net` stack (fresh smoltcp state, new
  `peer.sock`/`udp.sock`) and the existing post-restore `sync` updates the
  guest hostname, clock and CRNG. No guest address or agent protocol change is
  needed for network identity; this composes with lane/agent's reseed/post-restore
  work without extra hooks.
* The parent keeps its IP/name; the clone gets its own name/IP and appears in
  peers' directories immediately after restore. Connections that existed inside
  the snapshot are gone (as with every restore: the new stack has no sockets),
  so stale guest connections reset on the next packet and reconnect by name;
  servers listening in the guest resume and are reachable at the clone's new
  overlay address. DNS answers in the clone for its own new name resolve to
  `127.0.0.1`; other peers resolve from the fresh directory.

### Measured performance (M1)

Conditions: M1 Pro, macOS 27.2.1, two 2-vCPU / 512 MiB Alpine 21 VMs on the same
named network, release build, direct VMM-to-VMM unix-socket path, 128 KiB
smoltcp TCP socket buffers (`TCP_BUF`), 1 MiB host AF_UNIX stream buffers, static
musl `bench/netprobe` binary inside the guests (compiled by
`tests/net-vm-e2e.sh`), 64 MiB one-way transfers and 2000 one-byte round trips;
shared testbed, not a quiet-host benchmark:

| Measurement | Result |
|---|---|
| TCP round-trip latency (2000 × 1-byte echo, 3 runs) | median **0.102–0.141 ms**, p95 0.16–0.18 ms, min 0.071–0.080 ms (an earlier same-code set: 0.133–0.163 ms median) |
| TCP throughput (64 MiB one-way, 3 runs, `client -> db`) | **199.9–203.0 MiB/s** (median 200.4 MiB/s; earlier same-code set 174–191 MiB/s) |
| `psql -h db` query round-trip (100 × `select 1`, one connection) | median **0.233 ms**, min 0.112 ms (earlier set: 0.186 / 0.120 ms) |
| DNS by name/alias | local answer, < 1 ms (busybox `nslookup`) |
| same-network TCP under `--net none --network` | works; internet egress still blocked (RST/refused) |

The host AF_UNIX default on macOS is only 8 KiB per direction, which capped the
same test at ~18 MiB/s before widening the peer socket buffers; the 128 KiB TCP
buffers also lift guest→host upload throughput. Throughput/latency are host-load
sensitive (shared testbed): two 3-run sets on the same code measured 174–203
MiB/s throughput and 0.10–0.16 ms median latency; 17–19 MiB/s was the
pre-buffer-width baseline. Compare the host-mediated
path: two VMM stacks + host loopback has extra process hops and is not used for
same-network traffic.

## Modes

At the VMM level `--net` selects the *backend*; the CLI's `--net` selects a
policy or a backend and compiles the policy down to `--net user --net-policy …`.
The one exception is `--net none`: without a named network the CLI passes
`--net none` straight through, so the VM has **no network device at all** (only
loopback). With `--network NAME` it instead compiles to `--net user
--net-policy none` so same-network peers work while all other egress is blocked.

| `--net` | What happens |
|---|---|
| `user` (or bare `--net`) | Built-in userspace NAT gateway. Zero setup, no privileges, no daemon. As a policy, the same as `full`. **`flintvm run` uses this gateway by default**, with the policy `full,host:none`. |
| `socket_vmnet` / `--net-socket PATH` | Talk to the socket_vmnet daemon. Kept for users who want the guest to have a real LAN address; needs the daemon installed as root. No policy engine. |
| `none` | No NIC at all (guest has only `lo`; no `eth0`). With `--network NAME`, a userspace NIC is kept with policy `none`: same-network peers work, all other egress is blocked (see [Egress policy](#egress-policy)). Live policy `none` on an existing userspace NIC also blocks all egress. |
| `full`, `dev`, `llm`, `allow:<…>` | Userspace gateway with that egress policy (see below). |

`socket_vmnet` and a policy are mutually exclusive: there is no place to enforce
the policy in that path.

## Egress policy

`--net` selects *where* the guest can go as well as how it gets there. The
policy is enforced in the userspace gateway, per VM, with no daemon. A new VM
gets `full,host:none`: the internet, but not the services on your Mac's
`localhost`.

| `--net` / policy | Egress |
|---|---|
| `full,host:none` (default) | All public destinations. The host's loopback, its LAN, link-local and cloud-metadata ranges are blocked. |
| `full` | The same, but `10.0.2.2` reaches every service on the host's loopback, including ports that other VMs publish. |
| `none` (policy) | No egress at all on a userspace NIC: DNS is answered `REFUSED` in-band, TCP gets an immediate RST, UDP gets ICMP administratively-prohibited. This applies to live `flintvm net policy NAME none` / JSON `{"mode":"none"}`, and to `--net none --network NAME` (same-network peers are exempt). Plain `--net none` without `--network` has no NIC at all instead. Host→guest port forwards keep working. |
| `dev` | Allowlist preset for development: package registries (PyPI, npm, crates.io, Go, Maven, Docker Hub), git hosts (GitHub, GitLab, Bitbucket, Codeberg) and the hosts they redirect to. |
| `llm` | `dev` plus model APIs (Anthropic, OpenAI, Google Gemini, Mistral, Groq, OpenRouter, Hugging Face, Ollama). |
| `allow:<item>,...` | Explicit allowlist, see below. |

An item is one of:

* `github.com` — the domain **and its subdomains**;
* `*.github.com` — subdomains only;
* `10.0.2.2/32`, `192.168.1.0/24`, `1.2.3.4` — an IP or CIDR (`cidr:` prefix
  accepted for clarity);
* `port:443` — restrict *all* allowlist entries to these destination ports
  (empty list = any port);
* `dev` / `llm` — expand a preset inline, e.g. `allow:dev,internal.corp`;
* `host:11435` — TCP to that port on the host's loopback via `10.0.2.2`, and
  nothing else on the host. A mode may also be followed by host ports alone:
  `dev,host:11435`, `none,host:11435` (this is how a plugin's declared
  `host_ports` reach its boxes).
* `host:none` — close the gateway (`10.0.2.2`, the host's loopback) except for
  `host:PORT` items, in every mode and whatever the other items say:
  `full,host:none,host:11435` is the internet plus that one host port. DNS
  through the gateway keeps working.

```
flintvm run --net allow:github.com,pypi.org -- pip install -r requirements.txt
flintvm run --net dev
flintvm run --net none -- sh -c 'ls /sys/class/net'  # only lo: no network device
flintvm run --net none --network app -- ...          # userspace NIC, peers only
flintvm run --net full,host:none,host:11435          # default, plus one port on the host
flintvm run --net full                               # default, plus all of the host's localhost
```

**How `allow` decides.** On every TCP connect and UDP flow the gateway checks,
in order: the port set, an explicit CIDR (this *overrides* the LAN and resolver
blocks, so `allow:192.168.1.0/24` really does reach your LAN), the known public
DNS/DoH resolver list, the LAN/metadata block, and finally a live DNS grant. A
DNS grant is an IP learned from an allowed name's `A` answer; it lasts for that
record's TTL, capped by `max_ttl_s` (default 300 s). Nothing else is reachable,
including raw IPs that were never resolved — that is what stops
`curl https://1.1.1.1` from bypassing the allowlist.

**DNS filtering.** The guest's resolver (`10.0.2.3`) is terminated by the
gateway, not blind-forwarded. A query is allowed only if its QNAME matches the
allowlist; denied queries get a proper `REFUSED` response (the guest sees a DNS
error, not a timeout) and are logged with the domain. In `full` mode DNS is
forwarded as before. DNS-over-TCP to `10.0.2.3:53` is **refused outside `full`
mode** — otherwise it would be a trivial filter bypass. The gateway's own
resolver IPs are never rewritten.

**DoH/DoT.** The guest can still try a hard-coded public resolver
(`1.1.1.1:443`, `8.8.8.8:853`, …). Those addresses are blocked by IP in `allow`
mode. The list is bounded and only covers well-known providers, so it is a
speed bump, not a guarantee — a determined guest can still reach a private
resolver. Treat it as "no accidental leakage", not as a security boundary
against malicious code.

### JSON form

`--net-policy` (VMM) and `POST /v1/vms/{key}/net` (daemon) accept the JSON
schema directly; `@path` reads it from a file:

```json
{
  "mode": "allow",
  "allow": {
    "domains": ["github.com", "*.pypi.org"],
    "cidrs": ["10.0.2.2/32"],
    "ports": [443, 80]
  },
  "allow_lan": false,
  "max_ttl_s": 300
}
```

`mode` is `full`, `none` or `allow`. The flat form
(`{"mode":"allow","domains":[...],"cidrs":[...],"ports":[...]}`) is accepted
too. `allow_lan` lifts the LAN/metadata block in `full` mode; in `allow` mode it
does not grant anything by itself. `max_ttl_s` caps DNS-derived grants.

The CLI passes a JSON object (or `@file`) through unchanged, which is the way to
set the knobs the one-line grammar does not cover:

```
flintvm run --net '{"mode":"full","allow_lan":true}'      # LAN + internet
flintvm run --net @policy.json
```

### Live updates and the audit log

The policy lives in the running gateway, so changing it needs no reboot:

```
flintvm net policy NAME                      # current mode, allowlist, generation
flintvm net policy NAME allow:github.com     # switch live; revoked sockets get RST
flintvm net log NAME                         # recent allow/deny decisions
flintvm net log NAME --since 128 --limit 200 # follow the log
```

Denials are also emitted on the daemon event stream as `net.denied`
(`flintvm events`), and the last 512 decisions are kept in memory per VM: sequence
number, time, action, protocol, destination, domain (when known), reason and
byte counts. `/v1/vms/{key}/net/log` and `/v1/vms/{key}/net` expose the same
data over HTTP. A policy change bumps a generation counter; the gateway then
re-checks every open connection and resets the ones the new policy no longer
allows, so tightening a policy is immediate rather than "after the download
finishes".

### Presets

The `dev` and `llm` lists are compiled in from
[`crates/flint-net/presets.json`](../crates/flint-net/presets.json). Point
`FLINTVM_NET_PRESETS=/path/to/presets.json` at your own file to change what the
names mean without rebuilding (same `{"dev": [...], "llm": [...]}` shape; `llm`
is `dev` plus the llm list).

### VMM flags

| flag | meaning |
|---|---|
| `--net-policy SPEC\|@FILE` | policy spec, JSON object, or a JSON file |
| `--allow-lan` | keep the LAN reachable in `full` mode |

`--net-policy` implies `--net user`. The control socket accepts
`{"op":"net_policy"}` (read), `{"op":"net_policy","spec":"..."}` or
`{"op":"net_policy","policy":{...}}` (write), and
`{"op":"net_log","since":N,"limit":K}`.

### What the policy cannot do

* It is **IP-based**. There is no TLS SNI or HTTP `Host` inspection, so two
  names on one shared CDN address are indistinguishable: allowing
  `example.com` also reaches anything else on the same IPs (and vice versa).
* Wildcards match DNS names, not IPs; a site that talks only to a raw IP needs
  a CIDR entry.
* `allow_lan` in `allow` mode still requires a CIDR or a DNS grant; it only
  stops the default block from firing first.
* A guest already running when a VM restarts starts from the configured policy
  again — live changes are not persisted to the VM record.

Why not make vmnet.framework the zero-setup path? It cannot work without
privileges. Verified on the M1 (macOS 27.2.1):

* `vmnet_start_interface()` in shared mode, normal user, no special
  entitlement → the start callback reports `VMNET_FAILURE`.
* The same binary ad-hoc signed with `com.apple.vm.networking` → killed by AMFI
  (SIGKILL) because the entitlement is restricted.

So vmnet needs either root (a daemon, socket_vmnet's approach) or an Apple-granted
entitlement. Neither is compatible with "install flintvm and run a VM".

## Address plan (slirp-compatible)

| Role | Address |
|---|---|
| Guest | `10.0.2.15/24` |
| Gateway (this stack) | `10.0.2.2` |
| DNS (this stack, forwarded) | `10.0.2.3` |
| Host loopback alias | `10.0.2.2:<port>` → host `127.0.0.1:<port>` |
| Named-network subnet | `10.89.N.0/24` (one per created network; `N` = 1..254) |
| Named-network member IP | `10.89.N.x` (x = 2..254), allocated by flintvmd per VM |

`10.0.2.2` makes the host's own loopback reachable from a guest whose policy
allows it, which is handy for local services and for tests. Named-network overlay addresses are
gateway-side only: the guest's own interface remains `10.0.2.15/24`, and the
gateway routes `10.89.0.0/16` to same-network peer VMMs (or resets it).

## Guest configuration

The VMM appends the contract from `docs/PROTOCOL.md` to the kernel cmdline:

```
flint.ip=10.0.2.15/24 flint.gw=10.0.2.2 flint.dns=10.0.2.3
```

`flint-agent` (or any init script) configures `eth0` statically from those. If
the guest ignores the cmdline — a stock cloud image, a distro ISO — the built-in
DHCP server answers DISCOVER/REQUEST and hands out the same address, prefix,
router and DNS server, so `udhcpc`/`dhcpcd`/`systemd-networkd` just work.

## How the gateway works

```
 guest virtio-net ── raw ethernet frames ──▶ FrameDev ──▶ smoltcp (TCP only)
        ▲                                       │                 │
        │                                       │                 ▼
        └──── RX channel ◀── FrameDev ◀── ARP/ICMP/UDP replies   TcpStream / UdpSocket
                                                                  (host sockets)
```

**ARP** is answered by smoltcp for every address the interface owns
(`10.0.2.2`, `10.0.2.3`).

**TCP is terminated, not bridged.** smoltcp runs in *AnyIP* mode: the interface
has a default route via `10.0.2.2` — its own address — so it accepts packets
addressed to *any* unicast IPv4 destination. A listening socket bound to an
unspecified address therefore accepts a connection to any server on that port,
and the socket's 4-tuple records the real destination. Replies are emitted with
that destination as their source, so **no address or checksum rewriting happens
at all**. The moment a connection is established, the gateway opens a host
`TcpStream` to the real destination (or the mapped one, see below) and relays
bytes in both directions with backpressure from the TCP windows.

Listening sockets are created on demand when the guest's SYN arrives: four
spare listeners per destination port, so a browser opening six connections to
`:443` at once is not serialized by the guest's SYN retransmit timer.

**UDP is NATed per flow.** A guest datagram to `ip:port` becomes a host
`UdpSocket` bound to an ephemeral port and connected to the destination; replies
are turned back into Ethernet frames that appear to come from the original
destination. Flow keys are `(guest port, destination)` so a QUIC connection and
a DNS lookup can coexist.

**DNS** is a UDP flow to `10.0.2.3:53` in the guest that maps to the host's real
resolver. Resolvers are discovered at startup from `scutil --dns` (macOS does
not keep `/etc/resolv.conf` authoritative) and fall back to `/etc/resolv.conf`.
If the first resolver does not answer within 700 ms the query is retried via the
next one (up to three). DNS over TCP works too, because `10.0.2.3:53` maps to the
resolver for TCP as well.

**Port forwards** are host `TcpListener`s (loopback by default) that, per
accepted connection, open a new TCP connection from the gateway address into the
guest. `--port 8080:80` is `127.0.0.1:8080` on the host → `guest:80`;
`--port 0.0.0.0:8080:80` binds all host interfaces (think twice: anyone who can
reach the host port reaches the guest).

**ICMP echo** to any address is answered by the gateway (synthetic, like slirp),
so `ping` works even for destinations that do not reply to ping.

**DHCP** is a minimal BOOTP server: OFFER/ACK with the fixed lease, subnet mask,
router, DNS and lease time. No lease database, no relay agents, no INFORM.

## Flags

| flag | meaning |
|---|---|
| `--net [user\|socket_vmnet\|none\|full\|dev\|llm\|allow:<…>]` | backend or egress policy (bare `--net` = `user`) |
| `--net-policy SPEC\|@FILE` | set the egress policy explicitly (implies `--net user`) |
| `--allow-lan` | keep the host LAN reachable under `full` |
| `--net-socket PATH` | socket_vmnet daemon socket (implies `socket_vmnet`) |
| `--port HOST:GUEST` | repeatable forward; also `ADDR:HOST:GUEST` |
| `--net-dns IP` | override the discovered host resolver (port 53) |
| `--no-net-dhcp` | do not answer DHCP (static-only guests) |

`--port` requires the userspace backend; socket_vmnet configures forwards on the
daemon instead.

The CLI lane maps `flintvm run -p 8080:80` to `--net --port 8080:80` and should
keep `user` as the default (pass `--net socket_vmnet` only on explicit request).

## Measured performance

M1 Pro, macOS 27.2.1, guest Linux 6.18.67-flint, 2 vCPU / 512 MiB, release build,
sandbox applied, ordinary user. Reproduce with `tools/net-smoke.sh`.

| Measurement | Result |
|---|---|
| DHCP lease via busybox `udhcpc` | `10.0.2.15/24`, router `10.0.2.2` |
| DNS `nslookup example.com` via `10.0.2.3` | resolves |
| `wget http://example.com` | 577 bytes, 200 |
| `wget https://example.com` (busybox TLS) | 577 bytes, 200 |
| 100 sequential tiny HTTP GETs via the gateway | 80–290 ms total, **0.8–2.9 ms each** |
| 50 MiB HTTP download from host loopback | **~556–714 MiB/s** across runs |
| `curl 127.0.0.1:18080` → guest `nc -l -p 8080` | response received |
| `ping 10.0.2.2` / `ping 8.8.8.8` | 0.2 ms / 0.07 ms (synthetic) |
| Egress policy `allow` vs `full`, 50 MiB download | 628 vs 622, 607 vs 598, 636 vs 665 MiB/s median across three runs (+1.0%, +1.7%, −4.4% — run-to-run noise) |
| Egress policy `allow` vs `full`, tiny HTTP GET | 0.70 vs 0.71, 0.69 vs 0.67, 0.66 vs 0.67 ms median |
| Denied TCP connect in the guest | RST in 2–6 ms (no timeout) |
| Policy acceptance (`net_policy_e2e.py` / `net_policy_cli.sh`) | 40/40 and 19/19 checks |

Throughput is bounded by the gateway's poll loop. `poll()` emits at most one
packet per socket per call, so the driver drains up to 64 egress packets per
iteration; before that change the same test measured ~36 MB/s. Deepening it
again (or using `poll_egress` in a spin until the tx buffer is empty) is the
next lever if a workload needs more. Repeated runs vary by up to 3x with host
load (the testbed is shared with other lanes): the ranges above are real
measurements of the same script.

## Sandbox interaction

The VMM applies a Seatbelt profile before guest code runs. In every mode except
userspace networking the profile keeps `(deny network-outbound (remote ip))` and
`(deny network-inbound (remote ip))`: the VMM itself has no network access.

The userspace gateway opens host sockets **by design**, so with `--net user`
those denies are omitted and `(allow network-outbound network-inbound
network-bind)` is granted instead. Note the order matters in a non-obvious way:
SBPL does *not* let a later allow override the filtered network deny — verified
with `sandbox-exec` on macOS 27 — so the deny must be absent, not overridden.
`FLINTVM_SANDBOX_DEBUG=1` prints the generated profile.

Named networks use host AF_UNIX sockets in the per-user run directory (0700):
the VMM's `peer.sock`/`udp.sock` listeners and outbound connections to peer
sockets. The `--net user` profile already allows `network-outbound`
(which covers AF_UNIX) and each VMM's run-directory subdirectory is already in
its writable paths via its vsock/control parent; outbound connects to a peer's
socket passed the sandbox on the M1 (verified by `tests/net-vm-e2e.sh`). The guest
itself cannot name or connect to another network's sockets; isolation is
enforced in `flint-net` from the flintd-provided directory.

Threat-model consequence: a compromised VMM in userspace-net mode can reach
whatever the host can reach, exactly like a compromised qemu+slirp. That is
inherent to doing NAT in the VMM process. The alternative — a separate
`flint-net` process — was considered and deferred for the MVP: it keeps the VMM
sandbox unchanged but doubles process management, signing and cleanup for the
VM's lifetime. The decision, the threat model and the out-of-process TODO live in
[docs/SECURITY.md](SECURITY.md); `NetStack` is already device-agnostic, so moving
it behind a unix socket is plumbing rather than a rewrite.

## Limitations (v1)

* **IPv4 only.** The guest gets no IPv6; `flint.ip` is IPv4.
* **No IP fragmentation.** Guest fragments are dropped (Linux guests emit
  MTU-sized segments, and jumbo UDP datagrams are rare; DNS over TCP covers big
  answers). Named-network UDP therefore carries at most one unfragmented IPv4
  UDP payload: **1472 bytes** (also bounded by macOS's 2048-byte AF_UNIX
  datagram default). TCP is the bulk path.
* **Named networks:** membership is flat (no network-to-network routing, no
  per-service ACLs or encryption — a network is a trust group of the same Mac
  user); local DNS names are single-label/exact-match name or alias entries, no
  wildcard/custom search domains; a paused VM stays advertised and connections
  to it wait while it is paused; membership/alias changes require recreating the
  VM; `socket_vmnet` is not supported with `--network`. Ping to a peer address is
  the gateway's synthetic ICMP reply, not an end-to-end probe (use a TCP/UDP
  service to verify a peer).
* **No multicast/broadcast forwarding.** mDNS, SSDP and LAN discovery do not
  cross the gateway. DHCP broadcast is answered locally.
* **No inbound connections except configured forwards.** There is no UPnP/NAT-PMP.
* **Plain DNS to the host resolver.** If the host uses DNS-over-HTTPS only and
  exposes no resolver socket, DNS will fail (retries are logged at debug level).
* **State is per process.** Snapshots do not capture the gateway; restoring
  starts a fresh stack in front of the resumed guest. Tested end to end
  (`tools/net-smoke.sh RESTORE=1`): snapshot, kill, `--restore`, then DNS, HTTP
  and a host→guest forward all work again. Two details make that reliable:
  user-mode MACs are stable constants (the guest's ARP cache keeps pointing at
  the right gateway across the restore), and the stack broadcasts gratuitous ARP
  for its addresses after startup. UDP/ICMP replies follow the guest MAC seen on
  the wire rather than the configured one. Existing TCP connections do not
  survive (the device state is torn down), and DHCP guests re-lease after the
  link bounce.
* **Port forwards bind loopback by default**; use `0.0.0.0:HOST:GUEST` to expose
  them, deliberately.
* **Throughput** is loop-bound (~556–714 MiB/s to a guest on the same machine). Fine
  for development, not a data-plane replacement.

## Snapshot, fork and restore

A snapshot captures the guest and its virtio-net device but not this gateway, so
a restore (or every fork of the snapshot) starts a fresh stack. That is safe
because the VM's network is entirely synthetic and private:

* The guest's static `flint.ip` address stays valid; nothing on the host side
  needs to be re-created.
* Gateway and guest MACs are fixed for user-mode networking, so the guest's ARP
  cache does not go stale; gratuitous ARP after startup repairs it anyway.
* Port forwards are re-bound when the restored VMM starts, so a forward can fail
  briefly while the old process still holds the port. Give each restore/fork its
  own host port, or restart the original VM first.
* UDP flows and TCP connections do not survive; the guest sees a link bounce and
  reconnects.

Verified: `RESTORE=1 tools/net-smoke.sh` snapshots a live guest, kills the VMM,
restores it (15 ms) and then resolves DNS, fetches over HTTP and serves a
forwarded request from the restored guest.

## Testing

```
cargo test -p flint-net -p flint-sandbox          # anywhere (Linux included)
cargo test -p flintd --test api named_networks     # daemon/API network lifecycle
tools/net-smoke.sh                                # on the M1, real VM
python3 bench/net_policy_e2e.py                   # on the M1, policy acceptance
sh bench/net_policy_cli.sh                        # on the M1, via flintvmd + CLI
tests/net-vm-e2e.sh                               # on the M1: named networks, postgres, forks, perf
```

`crates/flint-net/tests/overlay.rs` drives two smoltcp guest stacks through two
flint-net stacks joined to one named network over real host unix sockets (DNS,
TCP, UDP and isolation). `tests/net-vm-e2e.sh` is the real-HVF acceptance test:
network lifecycle, DNS by name/alias, TCP/UDP, cross-network isolation and raw
overlay-IP denial, `--net none --network` peers + blocked egress, postgres in one VM with
`psql -h db` from another, two postgres forks joining with new names/IPs and
working `psql`, workspace network create/fork, and throughput/latency measured
with `bench/netprobe.rs`.

`crates/flint-net/tests/guest.rs` drives a second smoltcp stack as the guest
over in-memory Ethernet wires and checks ARP, TCP NAT, UDP NAT, port forwarding,
DHCP, ICMP and a multi-MiB transfer against real host sockets on 127.0.0.1.
`tools/net-smoke.sh` is the acceptance test: it builds a throwaway Alpine rootfs
with a shell init (DHCP, DNS, HTTP, HTTPS, latency, throughput, forward) and
boots it with the sandbox on. `bench/net_policy_e2e.py` boots the agent rootfs
with `allow`/`none`/JSON policies and checks: an allowed domain resolves and
fetches, a disallowed name is `REFUSED`, raw IPs to a known resolver and an
unlisted host are refused in milliseconds, LAN and metadata ranges are refused,
a policy change applies live (and revokes an open connection), the audit log
carries the denials with domains and byte counts, host→guest forwards still work
in `none` mode, and `allow` costs <2% of `full` throughput.

`bench/net_overhead.py` is the focused version of the last check (one VM, 50 MiB
downloads alternating `full`/`allow`, best and median reported); it can wait for
a quiet host first:

```
python3 bench/net_overhead.py --wait-quiet 600
```

## Prior art

The model — terminate the guest's TCP in a user-space stack, NAT its UDP, forward
DNS, and proxy port forwards — is libslirp's (qemu) and gvisor-tap-vsock's
(gvproxy). flintvm's implementation is original Rust on top of
[smoltcp](https://github.com/smoltcp-rs/smoltcp) (0BSD); no libslirp or gvproxy
code is linked or vendored. The DHCP server is a small, purpose-built BOOTP
implementation.
