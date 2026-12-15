# Security policy

flintvm runs virtual machines. The VMM and the guest agent are security-sensitive
code, and the project is **alpha**: it has not been audited, fuzzed to the level
of production hypervisors, or hardened against hostile guests.

## Supported versions

| Version | Supported |
|---|---|
| 0.1.x (alpha) | Best effort; fixes land on `main` and the next release. |
| < 0.1 | Not supported. |

## Report a vulnerability

Please do **not** open a public issue. Use GitHub's private vulnerability
reporting for the repository: **Security → Report a vulnerability** (this opens a
private advisory visible only to maintainers). If you cannot use that flow,
contact a maintainer directly on GitHub and ask for a private channel.

Include:

- the flintvm version (`flintvm --version`), macOS version and Mac model,
- the guest image/kernel if relevant (`uname -a` in the guest),
- a description, impact, and the smallest reproduction you can manage,
- whether you are willing to be credited.

We aim to:

- acknowledge within 3 working days,
- confirm scope and severity within 7 working days,
- ship or coordinate a fix within 90 days, sooner for critical issues,
- credit reporters in the advisory unless you prefer otherwise.

Do not test against other people's machines or data. Never send us secrets,
private keys or personal data; redact logs.

## Threat model (1.0)

**What flintvm tries to protect**

- Your Mac from a malicious *guest*: the hypervisor boundary is the intended
  isolation boundary, but it is not yet claimed as proven. Treat the guest as
  trusted code.
- Your account from other local users: the daemon API is a unix socket with mode
  0600 under `~/.flintvm`; there is no TCP listener.
- The supply chain: release tarballs are published with a sha256, and
  `install.sh` refuses to install a tarball whose checksum is missing or wrong.
  `flintvm-vmm` is ad-hoc signed with the single entitlement it needs.

**Out of scope for 1.0**

- Running untrusted or multi-tenant workloads. Do not do it.
- Guest-to-host escapes through a deliberately malicious kernel or device
  driver. Report them anyway; they matter.
- A compromised local account with access to your `~/.flintvm` (it can read
  snapshots and talk to the daemon).
- Port forwards reachable from your LAN: the userspace NAT binds local
  interfaces by design. Do not publish ports you would not expose.
- Named-network peers are mutually trusting. VMs attached to the same named
  network can reach each other by name/alias and raw overlay IP over TCP/UDP
  **regardless of each VM's `--net` egress policy** (including
  `--net none --network NAME` or an `allow:<...>` allowlist); attaching both is
  the explicit opt-in. A plain `--net none` without `--network` is the stronger
  boundary: the VM boots with **no network device at all** (only loopback), not
  a policy-blocked NIC. There is no per-connection authentication, encryption or
  ACL inside a network beyond membership, and the data path is a same-user host
  unix socket under the 0700 run directory. Treat a network as a trust group and
  keep mutually untrusted VMs on different networks or no network.
  Cross-network traffic is denied in the gateway (all `10.89.0.0/16` addresses
  not in this VM's live directory are reset/prohibited/audited as `isolated`).
  `flintvmd` owns the directory and may push membership updates over each VMM's
  control socket; a compromised VMM or local same-user process could spoof a
  peer handshake source address (same-user processes are already in scope for
  the API/socket and snapshots). See `docs/NETWORKING.md` and
  `docs/SECURITY.md`.
- Cross-VM access via the host loopback (`10.0.2.2:<published port>`) is
  available from any VM with a userspace NIC whenever a target VM publishes a
  port; the guest-side target is reachable to any such VM (and, with
  `0.0.0.0:HOST:GUEST`, the LAN). Publishing is deliberate; unpublished services
  have no inbound path. Host-mediated guest→host traffic still obeys the calling
  VM's egress policy for `10.0.2.2`. A plain `--net none` VM has no NIC and
  cannot dial host ports at all (host→guest published forwards still work via
  the agent vsock).
- Plugin host ports: a plugin manifest may declare `[flintvmd] host_ports`,
  host-loopback TCP ports its boxes may dial at `10.0.2.2` whatever their
  egress preset (shown at consent; a new port asks again). The gateway
  allows TCP to exactly those ports on the gateway address; other host ports,
  UDP/ICMP to the host and the LAN stay blocked. Whatever listens there is
  reachable from every box of that plugin, so it is part of the plugin's
  attack surface: it should treat boxes as untrusted clients. The grant is
  stored in each box's policy (`dev,host:11435`); the scoped daemon refuses to
  start or fork a box whose ports the plugin no longer declares. Local VMs
  are not affected (`full` already maps `10.0.2.2` to host loopback).
- Snapshot confidentiality: `memory.bin` and `disk.img` are plaintext and can
  contain credentials. There is no encryption at rest yet. Flip-side of the
  threat model: managed-secret scrubbing before snapshots is fail-closed for
  the agent's map and `/run/secrets` (verified with `secrets_status`), but it
  does not sanitise running-process memory (env/argv/heap/children), copies
  elsewhere in the guest, or residual bytes in guest RAM/page cache that the
  memory snapshot still contains. See `docs/SECURITY.md`.
- Denial of service through resource exhaustion; the daemon enforces a memory
  budget but is not a sandbox for hostile guests.

## Hardening notes

- HVF requires the `com.apple.security.hypervisor` entitlement; flintvm does not
  request broad entitlements, and the signature is ad-hoc (no Developer ID).
- The VMM applies a seatbelt sandbox profile (`crates/sandbox`) for its own
  process; see the code for the current allowlist.
- Images are resolved as `linux/arm64` and layers are verified by digest before
  extraction. The ext4 builder runs `mke2fs`/`debugfs` as your user, not root.
- Release artifacts are built from tags in CI; the release job verifies the
  tarball checksum and the `flintvm-vmm` entitlement before publishing.
- Snapshot/fork/warm-stop secret scrubbing fails closed unless
  `--allow-secrets-in-snapshot` is passed; see `docs/SECURITY.md` for exactly
  what is and is not removed.
- Restore/fork RNG reseed uses confirmed host entropy (`RNDADDENTROPY` +
  `RNDRESEEDCRNG`) plus the kernel VMGenID interrupt. Images with an older
  agent fall back to **VMGenID-only** by default (measured to diverge across
  20 × 8-clone forks), get a one-line warning, and are recorded as
  `rng_reseed: "vmgenid-only"`; set `FLINTVM_STRICT_RESEED=1` or config
  `strict_reseed` to fail closed instead. Requested `--on-fork`/`--env`
  features always fail closed when the agent lacks them. See
  `docs/SECURITY.md` for guarantees and residual window.
- Named networks keep isolation in `flint-net` (no flintvmd data-plane relay):
  the gateway answers local DNS only from the flintd-pushed directory and only
  opens TCP/UDP to live same-network peer VMMs (`peer.sock`/`udp.sock` under the
  0700 run directory); all other `10.89.0.0/16` destinations are refused before
  egress policy checks. `flintvmd` runs a best-effort directory push over each
  VMM's authenticated-by-0700-dir control socket.

## If you are unsure

Open a private advisory and ask. A report that turns out to be a known
limitation is still useful; we would rather triage it than miss it.
