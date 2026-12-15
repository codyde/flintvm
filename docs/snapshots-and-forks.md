# Snapshots and forks

Snapshots are why flintvm exists. A container runtime can checkpoint a process
tree, but it cannot save a kernel's CPU state, and most macOS VM tools cannot
save a VM while the screen is locked. flintvm saves the whole machine — vCPUs,
GIC, guest RAM and disk — to plain files, and restores it without booting
Linux.

## Why not Virtualization.framework

Apple's Virtualization.framework has `saveMachineStateToURL:` and
`restoreMachineStateFromURL:`. They work, but the saved state is encrypted with
a key managed by the Secure Enclave and tied to the logged-in session. Restoring
requires an unlocked screen and the right key material, which rules out the two
places snapshots are most useful:

- **CI and servers**, where nobody is logged in at the console, and
- **a laptop with the lid closed or the screen locked**, where a background job
  should still be able to restore a warm VM.

flintvm drives Hypervisor.framework directly instead. We capture the vCPU
registers, GIC state and guest RAM ourselves and write them as ordinary files
that the VMM can map back. No Secure Enclave involvement, no unlocked-screen
requirement, and snapshots can be copied, diffed and garbage-collected like any
other data.

## What a snapshot contains

A snapshot is a directory:

```
~/.flintvm/vms/<id>/snapshots/clean/
  vmstate.json    magic "ignition-snapshot-v3", version, vCPU checkpoints, devices
  memory.bin      guest RAM (full snapshot) or packed dirty pages (diff layer)
  dirty.idx       page indices for a diff layer (absent on the base)
  gic.bin         GIC distributor/redistributor state
  disk.img        APFS clone of the VM's writable disk
  manifest.json   name, memory size, vCPU count, full|diff, parent
```

The guest is paused for the rendezvous, the state is written into a `.tmp`
directory, and the directory is renamed into place. A crash mid-snapshot leaves
`<name>.tmp`, never a half-written snapshot that `--restore` would read.

`vmstate.json` includes one `VcpuCheckpoint` per online core (MPIDR + `VcpuState`)
and typed device records. Restore fails early if the snapshot's magic or version
does not match the VMM binary.

A full snapshot's memory file is the guest RAM size. A diff snapshot records
only pages dirtied since its parent, which keeps periodic checkpoints cheap.
Diff layers form an immutable parent chain resolved by `manifest.json`.

## Restore path

Restore does not re-run the boot path:

1. Map the disk clone and the memory file. Memory is mapped
   **`MAP_PRIVATE`**, so the file stays clean and many VMs can share its pages.
   The sparse memory file's allocated extents (`SEEK_DATA`/`SEEK_HOLE`) are
   prefetched in parallel with `MADV_WILLNEED` over a temporary mapping,
   overlapped with VM/GIC/device setup; holes are never read and the temporary
   mapping is unmapped before vCPUs run, so footprint and fork CoW sharing are
   unchanged. On a warm cache a cheap `mincore` sample skips the prefetch.
2. Create the VM and GIC, rebuild devices from the device records, and map the
   guest RAM at the addresses the snapshot expects.
3. Restore each vCPU's registers and the GIC state at the reset barrier.
4. Let the agent reseed the guest clock and RNG (`sync` op), and re-establish
   vsock/net connections.

Most of restore is page-table setup, not booting Linux: the VMM's internal
restore takes ~5–7 ms, and restore → first agent reply is **18.9 ms p50**
(19.9 ms p90, n=50) on the M1 Pro, after devices re-assert their IRQ lines
post-GIC-restore. The guest agent re-seeds the clock/RNG and sets the clone's
hostname in the same restore sync.
The vsock transport is explicitly reset on restore, so every clone starts with
a clean agent connection. Forked clones are restored in parallel with staggered
starts and tight readiness retries.

## Forking

`flintvm fork SOURCE -n N`:

- takes a snapshot (if `SOURCE` is a running VM) or reuses a named snapshot,
- creates N VM records with their own ids, names and writable disks,
- boots each `flintvm-vmm --restore …` against the same snapshot directory.

Guest RAM is shared copy-on-write through the `MAP_PRIVATE` mapping. A clone
only consumes memory for pages it writes; the rest point at the same physical
pages as the snapshot. Disk images are APFS `clonefile(2)` clones, so they too
start out sharing blocks.

Measured on the M1 Pro testbed:

| Measurement | Result |
|---|---|
| Restore → first agent reply | 18.9 ms p50 (p90 19.9 ms, n=50) |
| Restore → first agent reply (4 vCPU, 512 MiB) | 18.5 ms p50 (p90 19.6 ms, n=50) |
| Cold boot (4 vCPU, 512 MiB) | 174 ms p50 (p90 184 ms, n=50) |
| Cold-cache restore, snapshot files evicted (512 MiB–2 GiB, 1–4 vCPU) | 25–34 ms p50 (was 49–53 ms; measured with idle foreign VMMs present; not gate-quality; see docs/benchmarks.md) |
| Fork 8 cold (512 MiB snapshot) | 37–43 ms p50 (was 55–59 ms) |
| Fork fan-out (raw VMM) 1 / 8 / 16 / 32 | 18.5 / 37 / 72 / 115 ms |
| Fork 8 (4 vCPU, 512 MiB) | 35 ms median wall (3 reps, zero failures) |
| Fork 8 via the CLI | ~110–130 ms |
| Snapshot (2 vCPU, 512 MiB, sparse disk) | 37–100 ms |
| Idle density | 64 of 64 clones in 395.5 MiB total (~6.1 MiB each) |
| Idle clone CPU | 0.25% p50, 1.4% max per VM |

Numbers vary with host load, disk state and image size. The CLI banner includes
daemon and APFS clone work; VMM-level numbers are lower.

## Restored processes keep their old connections (important)

A snapshot resumes **running processes exactly as they were**, including open
TCP connections, database pools, listening sockets, timers and in-memory
configuration. A forked web app therefore stays connected to the *parent's*
database, queue or upstream service unless you make it reconnect. Likewise,
processes that read config only at startup keep the old values even when you
pass new overrides.

Use `--on-fork CMD` to run a post-restore hook in every clone after the RNG
reseed and before the clone reports ready, and `--env KEY=VALUE` (repeatable)
to write overrides to `/run/flint/env` so apps/hooks can re-read them:

```sh
flintvm snapshot base --name clean \
  --on-fork 'killall -HUP myapp || start-myapp' \
  --env DB_HOST=postgres-db.internal
flintvm fork clean -n 4
# or override per fork:
flintvm fork clean --name clone-1 \
  --on-fork 'exec /usr/local/bin/myapp --reconnect' --env DB_HOST=other-db
```

The hook runs as `/bin/sh -c CMD` with the image defaults, secrets and
`/run/flint/env` in its environment plus `FLINTVM_FORK_INDEX` (0-based clone
index), `FLINTVM_VM_NAME` (clone name) and `FLINTVM_PARENT` (`VM/SNAPSHOT`); the
same values are also set as `FLINT_FORK_INDEX`, `FLINT_VM_NAME` and
`FLINT_PARENT` until 0.4.0. Its
stdout/stderr go to the VM console log; a non-zero exit fails the restore and
removes the clone. `flintvm fork` and `flintvm workspace fork` accept the same
flags; `snapshot` records them as defaults for later forks. The hook needs a
current guest agent (feature `on-fork`); rebuild old images with
`flintvm pull IMAGE --refresh`.

## Using it

```sh
flintvm run -d --name base -m 256m alpine   # keep a warm VM
flintvm snapshot base --name clean          # 37–100 ms, at most 4 vCPU
flintvm snapshots ls                        # VM NAME KIND MEM SIZE AGE ID
flintvm fork clean -n 8                     # 8 running clones, ~110–130 ms
flintvm exec <clone> -- make test
flintvm rm -f <clone>
flintvm snapshots rm base/clean
```

`flintvm fork SOURCE --no-start` creates clones without booting them. A clone can
itself be snapshotted, producing a diff layer whose parent is the snapshot it
was restored from (as long as that parent is immutable).

## Semantics and limitations

- **Host-specific by design.** Snapshots contain CPU and device state for this
  VMM build and this Mac. Restoring on a different macOS build or chip is not
  supported; a host fingerprint check is planned. Treat snapshots as a fast
  local checkpoint, not a portable image format.
- **At most 4 vCPUs.** VMs with more than 4 actual vCPUs are refused with a
  hint (requested vCPUs are clamped to the host's core count at create, so a
  2-core CI runner cannot end up with a 3-vCPU VM). 1–4 vCPU snapshots restore
  all vCPU checkpoints, per-vCPU GIC/vtimer state and device IRQ routes;
  vCPUs parked in WFI or PSCI CPU_OFF at capture time restore correctly (an
  offline core stays offline until a later PSCI CPU_ON).
- **Size is RAM + disk, logical.** A 512 MiB VM with a 2 GiB root disk reports
  ~2.5 GiB logical because the disk is cloned alongside guest RAM. APFS clones
  share blocks until something writes, so the allocated size is much smaller;
  `flintvm snapshots ls` reports logical size. A snapshot pins its disk until it
  is deleted.
- **Snapshots are plaintext.** `memory.bin` can contain keys, tokens and
  customer data; `disk.img` contains the guest filesystem. Protect `~/.flintvm`
  like you protect a VM disk. There is no encryption at rest yet.
- **Restore outliers.** Sparse snapshot memory extents are prefetched on restore
  (see Restore path), so with snapshot files evicted by the rootless `msync`
  method a restore measures 25–34 ms p50 (was 49–53 ms; measured with idle
  foreign VMMs present; not gate-quality); about one restore in 500 still shows
  a ~1 s first reply (under investigation; medians unaffected).
  The older 0.2–1.2 s soak-warmup/first-restore figure has not been re-measured
  with prefetch.
- **Entropy and time.** Every restore gets fresh entropy through three paths:
  the VMGenID interrupt (a new 16-byte random generation ID injected before
  vCPUs resume; Linux reseeds its CRNG in the interrupt handler), the VMM's
  acknowledged raw seed push to the agent (vsock 9000), and flintvmd's `sync`
  op (64 host bytes with `RNDADDENTROPY` + `RNDRESEEDCRNG`). `sync` replies
  only after the kernel accepts both ioctls, and the VM reports
  `rng_reseed: "confirmed"`. Images with an older agent keep working via
  VMGenID-only with a one-line warning and `rng_reseed: "vmgenid-only"`
  (measured 20 × 8-clone forks all divergent); `FLINTVM_STRICT_RESEED=1` or
  config `strict_reseed: true` makes that fail closed with a
  `flintvm pull IMAGE --refresh` hint. Requested `--on-fork`/`--env` always fail
  closed when the old agent lacks those features. `--no-reseed` disables only
  the VMM push. See [SECURITY.md](SECURITY.md).
- **Identity.** Each clone gets its own hostname and a distinct MAC address, but
  inherits the image's machine-id and SSH host keys. Rotate those in the image
  (or on first boot) if clones must not share them.
- **Networking.** A restored VM reconnects its virtio-net queues and bounces the
  carrier so the guest's network manager sees a link event. Port forwards are
  re-established by the VMM.
- **Display state** (when a GUI is attached) is captured at the scanout size it
  was created with; a base snapshot must be restored at that resolution.

The snapshot format is versioned (`ignition-snapshot-v3`). We will bump it when
the layout changes; restoring an older snapshot then fails with a clear error
and the VM cold-boots instead.
