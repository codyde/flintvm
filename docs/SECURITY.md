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

## Guest networking details

* The guest's subnet (`10.0.2.0/24`) is private to its VMM; nothing is bridged.
* DNS from the guest is forwarded in plaintext UDP/TCP to the host resolver. A
  host that only offers DNS-over-HTTPS will not resolve for the guest.
* mDNS/SSDP and other multicast/broadcast traffic is not forwarded.
* ICMP echo is answered by the gateway, not the real destination (synthetic).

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

## Snapshot restore and fork RNG guarantees

Restoring a VM from a memory snapshot resumes the kernel's CRNG state verbatim;
without help, sibling clones would produce identical `getrandom(2)` /
`/dev/urandom` output (identical keys, nonces and session tokens). flint uses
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
3. **Daemon `sync` (authoritative, fail-closed).** After restore, flintd sends
   `sync` with 64 fresh host bytes (plus hostname/secrets/hook/env). The agent
   credits the bytes and forces `RNDRESEEDCRNG`; it replies `synced` only after
   both ioctls and any post-restore hook succeed. flintd also requires the
   agent's `rng-reseed` feature (and `on-fork`/`fork-env` when requested);
   images with an older `/sbin/flint-agent` are rejected with a
   `flint pull IMAGE --refresh` hint. A fork is all-or-nothing: any clone that
   cannot confirm reseed is removed and the whole fork returns an error rather
   than leaving a clone that shares CRNG state. `--no-reseed` on `flint-vmm`
   only disables mechanism 2 for debugging/benchmarks; VMGenID and flintd's
   feature-gated `sync` remain active.

Why `RNDADDENTROPY` alone was insufficient: once the CRNG is ready,
`credit_init_bits()` is a no-op, so newly mixed bytes do not change CRNG output
until a later periodic reseed (up to minutes). The explicit `RNDRESEEDCRNG`
ioctl is what makes the new entropy take effect immediately.

Residual risk: a restored process that was already inside a kernel path when
the snapshot was taken could observe RNG output between vCPU resume and
flintd's userspace `sync`; VMGenID's in-kernel reseed is the first line of
defense and runs at interrupt delivery on resume, and the VMM's agent push
races to add secret host entropy as soon as the agent thread is scheduled.
Workloads requiring strict handoff should still avoid restoring mid-key-
generation processes or restart RNG-dependent services via `--on-fork` after
the clone is ready.

Post-restore hooks and overrides: `--on-fork` and `--env` are daemon inputs
from the local user (like `--secret`); `/run/flint/env` is mode 0644 tmpfs and
must not contain secrets. Hook failure fails the restore/fork closed.

## Reporting

See the repository `LICENSE`/`NOTICE` for provenance. Security issues should go
to the maintainers privately rather than a public issue.
