# flintvm benchmarks

Performance and soak testing of flintvm microVMs on Apple silicon, driven by
`bench/bench.py` against the real `flintvm-vmm` binary and the real guest agent
(`crates/flint-agent`). No mocks.

## Testbed

| | |
|---|---|
| Machine | Apple M1 Pro, 8 cores, 16 GiB |
| OS | macOS 27.2.1 (26B131) |
| Hypervisor | Hypervisor.framework, one `flintvm-vmm` process per VM |
| Guest kernel | `~/flint/assets/vmlinux-flint` (Linux 6.18.67 flintvm build) |
| Guest agent | `crates/flint-agent`, static aarch64-musl, built by `scripts/build-agent.sh` |
| Guests | 512 MiB, 1–4 vCPU, 256 MiB Alpine ext4 rootfs |

The Mac is shared with the other flintvm lanes. Every run records the 1-minute
load average, the number of `flintvm-vmm` processes the benchmark did not start,
and the macOS memory-pressure level. **A run is only publishable if it started
with 1-min load < 8 and zero foreign `flintvm-vmm` processes**; the harness
enforces that with a gate and skips (rather than collects) a section otherwise.

## How to run

```sh
# on the Mac, from the worktree root; builds+signs the VMM, builds the agent,
# builds a throwaway Alpine rootfs with /sbin/flint-agent
python3 bench/bench.py all            # every section, gated per section
python3 bench/bench.py cold --n-cold 50 --cpus 1,2,4
python3 bench/bench.py restore --n-restore 50 --cpus 4
python3 bench/bench.py coldrestore --cpus 1,2,4 --mem 512 --n-restore 20 --n-cold-restore 20 \
  --cold-fork 8 --fork-reps 10
python3 bench/bench.py fork --fork 1,2,4,8,16,32 --cpus 4
python3 tests/stress-vcpus.py --cycles 30   # 1-4 vCPU busy/idle snapshot+restore+fork cycles
python3 bench/bench.py density --max-clones 64
python3 bench/bench.py soak --n-soak 500
python3 bench/bench.py soak4 --n-soak4 200 --soak4-rounds 4 --soak4-concurrent 16
python3 bench/bench.py net             # runs tools/net-smoke.sh

# wait for a quiet window, then run everything (detached is fine)
nohup bench/wait-quiet.sh >/dev/null 2>&1 &   # log: ~/flint/work/bench/quiet-run.log

python3 bench/report.py bench/results/<date>.json   # HTML + feed cards
```

`--force` collects numbers anyway and marks every section `dirty`; the report
shows a red banner so dirty data cannot be mistaken for a published run.
`--max-load`, `--max-foreign`, `--wait-s` tune the gate.

## What is measured

* **Cold boot** — wall time from `Popen(flintvm-vmm)` to the first valid `pong`
  frame from the agent on vsock 5252 (`CONNECT 5252\n` on the VMM UDS, then a
  length-prefixed JSON request). The guest's own `uptime_ms` from the pong is
  recorded to separate host-side setup from guest boot. n=50 per CPU count.
* **Restore** — one snapshot of a warmed guest, then n sequential restores, same
  start→pong measurement, plus per-clone `footprint -p` `phys_footprint`.
* **Cold-cache restore** — the same sequential restore, but before every cold
  sample `bench.py coldrestore` evicts every file in the snapshot directory with
  `msync(MS_INVALIDATE)` (rootless cold cache; see below), verifies
  `memory.bin` has zero resident pages with `mincore`, and records warm and cold
  p50/p95 per vCPU/RAM configuration; fork-8 cold evicts before each fan-out.
* **Fork fan-out** — N concurrent restores of that snapshot; wall time from the
  first spawn to the last pong, failures, per-clone footprint, `vm_stat` deltas.
* **Density** — idle restored clones started one at a time until a ping fails,
  macOS reports memory pressure above normal, or 64 clones exist. Also measures
  **idle CPU per clone** two ways: instantaneous (delta of `ps -o time=` over a
  2 s window) and the `ps -axo %cpu` average. A spinning vCPU shows up here.
* **Soak** — 500 `boot → ping → control stop` and 500 `restore → ping → SIGTERM`
  cycles; failures keep their console-log tail; afterwards: live VMMs, socket
  files, instance dirs, `df` delta and free memory.
* **4-vCPU soak** — snapshot a 4-vCPU guest, 200 sequential restores and 4
  rounds of 16 concurrent restores, every clone must answer ping, idle CPU is
  sampled for each round.
* **Network** — `tools/net-smoke.sh` (DHCP, DNS, HTTP, HTTPS, 100-request
  latency, 50 MiB download, host→guest forward).

## Why restore looked slower than boot (fixed)

The first clean suite measured restore → first pong at **p50 225 ms** while a
cold boot was 122 ms. That is impossible for a warm snapshot, so I instrumented
every stage: process start, the VMM's `running` event, the first accepted vsock
CONNECT, the `OK` line, and the first pong frame.

The trace (µs since `Popen`) showed the VMM doing its part instantly:

```
vsock CONNECT parsed   +2.333921
vsock REQUEST written  +2.339418     <- into the guest's RX ring
VMM running event      at 9-19 ms
guest kick (TX q1)     +233.293       <- 230 ms later
vsock OK written       +237.462
```

Connecting **50 ms after `Popen`** instead of immediately returned `OK` in
**1 ms**, and the guest was up in every case at ~17–20 ms. So the request was
written into the guest ring, the interrupt was raised, and then lost: the raised
SPI was programmed into the GIC *before* `run_restored` applied the snapshot's
GIC state, and `hv_gic_set_state` replaced the distributor, dropping the pending
line. The guest only served the request on its next unrelated interrupt, which
for this snapshot is ~200 ms out.

Fix (lane/net `30e73e0`): `BusDevice::reassert_irq` (no-op by default),
`VirtioMmio` re-applies its line when `interrupt_status != 0`, and the restore
leader calls `Bus::reassert_irqs()` right after `gic_restore`, before any vCPU
runs. This covers vsock, net and input alike. **Restore → first pong went from
225 ms to 18.9 ms p50**, matching the VMM lane (30 ms including different
instrumentation) and flintvmd (49–59 ms end to end).

One edge effect remains, documented below: roughly one restore in 500 shows a
~1.015 s first reply (suspiciously exactly 1 s: looks like a timeout in the
guest/vsock path, still open). Separately, with the **snapshot files evicted**
from the page cache by the rootless method below, parallel extent prefetch cuts
restore p50 from **49–53 ms to 25–34 ms** (warm 17.5–19.0 ms). An older, broader
**0.2–1.2 s** first-restore figure came from soak warmups / first restores after
idle, not from this reproducible snapshot-file-eviction method, and has **not
been re-measured with prefetch**; it is kept only as a historical caveat.

## Cold-cache restore: method, profile and prefetch fix

### Rootless cold-cache method

`purge` needs root. `bench/bench.py coldrestore` instead opens each regular file
in the snapshot directory, maps it `PROT_READ | MAP_SHARED`, and calls
`msync(addr, len, MS_INVALIDATE)` (then unmaps it); this drops the file's clean
pages from the macOS unified buffer cache without modifying the snapshot or
copying it. On the M1 the syscall takes ~0.4 ms for the 512 MiB memory file.
The harness runs `sync` once after capturing the snapshot, then evicts every
cold sample (and before every cold fork fan-out) and checks the first eviction
with `mincore`: resident pages of `memory.bin` go to **0** (warm state is
~2,370 resident 16 KiB pages for a 512 MiB guest, ~4,324 for a 2 GiB guest).
No sudo, no unrelated 10 GiB read, and no reliance on host memory pressure.
This is the reproducible **snapshot-files-evicted** condition used for every
before/after number below; it is narrower than the historical soak-warmup
observation described next. A system-wide `purge` would additionally evict the
VMM executable and shared libraries, so treat that as a separate, larger
condition.

**Provenance of the old 0.2–1.2 s figure (not re-measured with prefetch).**
Git history shows it was not produced by a `purge`/system-wide experiment.
`b93434e` described a rarer ~0.5–1.1 s stall, 1 in 20 restores, always the
first clone after an idle period (it disappeared with `--no-reseed`); `c25e06b`
recorded the soak's untimed first-restore warmup as **200–1174 ms** depending on
how much of the 512 MiB snapshot memory file was still in the page cache (the
committed 2026-12-14 soak JSON records `warmup_ms: 289.8`). That range was never
reproduced under the controlled `msync` snapshot-file eviction above, and we
have **not re-measured it with prefetch**; it is therefore kept only as a
historical caveat, not used as a before measurement.

### Where cold time went

Profiling the baseline `Restore-breakdown` and the start→pong gap showed the
VMM setup is not the cold cost:

* Internal VMM restore (`chain`/`read`/`clone`/`mmap`/`diff`/`vm`/`gic`/`map`/
  `protect`/`dev`) was **1.9–2.2 ms p50 cold** and **1.7–2.1 ms p50 warm**,
  with device setup ~0.3 ms, GIC ~0.8–1.4 ms, MMIO/memory mapping <0.1 ms and
  the APFS disk `clonefile` ~0.08 ms (the disk image is not read on restore).
  Reading `vmstate.json` + `gic.bin` was 0.1–0.5 ms.
* The extra ~48 ms cold vs warm on 512 MiB happened **after** the VMM handed
  control to the restored vCPUs: start→pong was 49–50 ms cold while the VMM's
  own restore log said ~2 ms ready. Those are guest page faults on the
  file-backed, `MAP_PRIVATE` `memory.bin`.
* A booted 512 MiB snapshot is sparse: 19–21 allocated extents, **38–41 MiB**
  of non-zero data in a 512 MiB file. The first ping touches ~728 16 KiB pages
  (~11.4 MiB), spread across almost every extent (e.g. 37 % of the first
  18 MiB extent, 62–85 % of several small extents, 5.8 % of the 10 MiB extent
  near the top of RAM), so the guest does thousands of scattered 16 KiB cold
  reads (~68 µs each) instead of large sequential reads (~2 µs warm). A 2 GiB
  guest has 20 extents / ~70 MiB allocated and the same failure mode.

### Fix: prefetch allocated extents in parallel, cheaply skip when warm

`crates/vmm/src/memory_prefetch.rs` + `run_restore` in
`crates/flint-vmm/src/bin/boot.rs`:

1. Discover allocated (non-zero) extents with `lseek(SEEK_DATA/SEEK_HOLE)`.
   Zero pages are holes and are never read or instantiated. This needs **no
   snapshot format change**: existing `ignition-snapshot-v3` files already are
   sparse; dense files return one whole-file extent, filesystems without hole
   reporting fall back to a whole-file extent, and any scan/open/mmap error is
   non-fatal (restore falls back to lazy faults).
2. Map the snapshot read-only through a **temporary** mapping and issue
   `madvise(MADV_WILLNEED)` over the extents in up to 4 background threads
   (1 MiB chunks, balanced largest-first), overlapping VM/GIC/device setup.
   The temporary mapping is unmapped when the workers finish, before the vCPUs
   run. The guest's own `MAP_PRIVATE` mapping stays lazy, so untouched pages
   are not pinned into `phys_footprint` and copy-on-write sharing across forks
   is unchanged (clone footprint stays ~6 MiB).
3. Warm path: after the temporary map, sample the first/mid/last page of each
   extent with `mincore` (~0.1 ms total). If all are resident, unmap and return
   without spawning any worker threads. Warm restore remains ~17.5–19.0 ms p50
   at both 512 MiB and 2 GiB.
4. Join before `manager.run_restored` so page-cache warming is complete before
   any vCPU runs. Cold internal restore now spends 10–18 ms including the
   bounded prefetch (instead of leaving unbounded per-fault latency in guest
   execution); the remaining 20–34 ms start→pong is the same warm path.

### Before/after measurements

M1 Pro (8-core, 16 GiB), macOS 27.2.1, kernel `vmlinux-flint`, 256 MiB Alpine
rootfs with `flint-agent`, raw `flintvm-vmm` start→first vCPU pong. **Condition:
snapshot files evicted** by the rootless `msync(MS_INVALIDATE)` method above
(not a system-wide purge). Each row is n=20 warm + n=20 cold sequential
restores of a fresh snapshot (one untimed warmup); fork-8 cold is 10 reps of 8
concurrent restores evicted before each rep. Baseline VMM sha
`9722d1ea141f8089`; prefetch VMM sha `ba955c3aa339995e`. Load is the 1-minute
average at section start; **measured with idle foreign VMMs present; not
gate-quality**: 6 idle foreign `flintvm-vmm` processes were present throughout
(one persistent host VM + five orphaned leftovers from another lane's e2e, all
~0 % CPU; load 2.7–5.8). We did not kill other lanes' processes; repeated
checks during the session never found a zero-foreign window, so the raw JSON
is not committed to `bench/results/` (the results contract there requires zero
foreign VMMs).

| Config | load base/new | warm p50 / p95 base (ms) | warm p50 / p95 after (ms) | cold p50 / p95 base (ms) | cold p50 / p95 after (ms) |
|---|---|---|---|---|---|
| 512 MiB, 1 vCPU | 5.81 / 5.35 | 17.90 / 20.75 | **17.52 / 20.51** | 49.42 / 50.98 | **25.44 / 26.45** |
| 512 MiB, 2 vCPU | 5.42 / 5.17 | 18.73 / 19.96 | **17.94 / 18.77** | 49.37 / 66.93* | **26.30 / 26.94** |
| 512 MiB, 4 vCPU | 5.07 / 4.99 | 18.17 / 19.09 | **18.42 / 21.96** | 50.13 / 51.54 | **28.10 / 108.20†** |
| 2 GiB, 1 vCPU | 2.72 / 3.94 | 17.20 / 17.84 | **18.95 / 21.78** | 52.07 / 76.95* | **30.54 / 32.78** |
| 2 GiB, 2 vCPU | 2.72 / 3.78 | 18.39 / 19.15 | **17.87 / 19.02** | 48.87 / 53.61 | **33.76 / 34.61** |
| 2 GiB, 4 vCPU | 2.67 / 3.78 | 18.51 / 19.88 | **18.89 / 19.75** | 52.64 / 54.42 | **33.44 / 53.49‡** |

\* Baseline cold p95 includes a host-scheduling outlier (512 MiB 2 vCPU max
334.2 ms; 2 GiB 1 vCPU max 289.9 ms). † After cold has two host stalls
(105.9, 151.7 ms), one 39.2 ms sample, and 17 samples ≤ 28.9 ms (p50 28.1 ms).
‡ After cold has host stalls of 49.1 and 136.9 ms; the other 18 samples were
≤ 36.6 ms (p50 33.4 ms). Host stalls also affect p95 elsewhere; medians are
stable. Warm medians are within noise of baseline (overall mean change ~+0.4 ms
across the six rows).

Cold restore medians fell **44–48 %** at 512 MiB and **31–41 %** at 2 GiB;
p95 fell **35–60 %** on the rows without large host stalls. Total cold restore
with snapshot files evicted is now 25–34 ms p50 (warm 17.5–19.0 ms). The
historical 0.2–1.2 s soak-warmup caveat has not been re-measured with prefetch
and is not claimed as fixed by these numbers.

### Fork-8 cold (512 MiB snapshot, 8 concurrent restores, 10 reps)

| Config | load base/new | before wall p50 / p95 (ms) | after wall p50 / p95 (ms) | clone footprint p50 base→after (MiB) |
|---|---|---|---|---|
| 1 vCPU | 5.81 / 5.35 | 54.57 / 56.90 | **38.34 / 42.49** | 6.1 → 6.0 |
| 2 vCPU | 5.42 / 5.17 | 59.28 / 66.98 | **37.07 / 37.30** | 6.2 → 6.5 |
| 4 vCPU | 5.07 / 4.99 | 55.68 / 59.34 | **42.85 / 46.03** | 6.7 → 6.75 |

Every one of the 8 clones answered ping in every rep (240/240 after, 240/240
before, zero failures). Per-clone footprint is unchanged (~6 MiB), confirming
the prefetch temporary mapping is unmapped and CoW sharing is preserved; warm
restore footprint is also unchanged (5.9–6.5 MiB p50). Unit tests: 8 new tests
in `crates/vmm/src/memory_prefetch.rs` (extent discovery, hole skipping,
chunk/worker planning, warm-skip and no-op paths); `cargo test -p flint-vmm`
77/77 passed; `tests/e2e-mac.sh` 35/35 passed (after merging main).

## A device bug this harness found (fixed)

While setting up the harness, idle guests turned out to burn about one host core
each. The vsock transport event queue (EVQ) was completing every posted buffer
with `len = 0` on each guest kick; the Linux driver treats that as an event,
refills and kicks again, looping at kernel speed: ~130k virtio IRQs/s, a guest
`kworker` at 100%, 60–95% of a host core per VM. It reproduced with the agent,
the spike init and both kernels, and disappeared only when the vsock device was
absent — so it was not restore-specific.

Fix (`crates/devices`, commit `a58b128`): leave EVQ buffers posted; the device
generates no transport events today. Measured on the M1, 6-second CPU sample of
the VMM process: **93.0% → 0.0–1.0%** for a booted 1-vCPU guest, guest
`loadavg 0.00`, ping and exec still working. This is a CPU-time measurement, so
it is independent of the host's background load. Unit regression test added.

## Results — 2026-12-14, quiet host

One gated suite plus three targeted re-runs (cold boot, fork, soak). Every
section below started with **0 foreign `flintvm-vmm` processes** and the 1-minute
load shown in its row (the gate requires < 8). Guests were 512 MiB, 2 vCPU
unless noted; kernel `vmlinux-flint` (`128a279a921cf965`), VMM
`41c9749e657de985`.

### Cold boot — process start → first agent pong (n=50 each)

| vCPU | load at start | min | p50 | p90 | p99 | max | guest uptime at pong (p50) |
|---|---|---|---|---|---|---|---|
| 1 | 2.25 | 110.1 ms | **122.1 ms** | 131.7 | 231.3 | 319.7 | 80 ms |
| 2 | 1.74 | 134.7 ms | **151.0 ms** | 165.0 | 178.0 | 179.4 | 96 ms |

The guest's own `uptime_ms` at the first pong is ~80–96 ms, so roughly 40–55 ms
is host side (fork/exec, HVF setup, FDT, device wiring, vCPU start) and the rest
is kernel + agent boot. A second 2-vCPU run reproduced p50 150.9/151.0 ms with
max 179–191 ms.

### Restore — snapshot once, then n sequential restores → first pong

| n | load at start | min | p50 | p90 | p99 | max | clone footprint (p50) |
|---|---|---|---|---|---|---|---|
| 50 | 2.90 | 17.9 ms | **18.9 ms** | 19.9 | 22.1 | 23.7 | 6.1 MiB |

The VMM's internal `Restore-time` is ~5–7 ms; the measurement adds process
start, the ~17 ms `running` event and the first vsock round trip.

### Fork fan-out — N concurrent restores of one snapshot, 3 runs each

| N | runs | wall median | per-run walls | footprint p50 | footprint max |
|---|---|---|---|---|---|
| 1 | 3 | **18.5 ms** | 23.0, 18.4, 18.5 | 6.1 MiB | 6.1 |
| 2 | 3 | **20.3 ms** | 19.2, 20.3, 20.3 | 6.1 | 6.2 |
| 4 | 3 | **24.2 ms** | 24.2, 24.5, 23.8 | 6.1 | 6.5 |
| 8 | 3 | **37.1 ms** | 37.1, 35.9, 37.1 | 6.3 | 6.6 |
| 16 | 3 | **71.5 ms** | 62.9, 83.1, 71.5 | 6.5 | 6.6 |
| 32 | 3 | **115.4 ms** | 115.4, 110.2, 115.5 | 6.5 | 6.7 |

Zero failures at every size. Wall time is first spawn → last pong. Every clone
costs ~6.5 MiB of physical memory because the snapshot's RAM is mapped
`MAP_PRIVATE` and untouched pages stay shared.

### Density — idle restored 512 MiB clones

64 clones (the cap) fit with **zero failures and normal memory pressure**
(load at start 3.66). Sum of per-clone `phys_footprint`: **395.5 MiB for 64 ×
512 MiB guests** (~6.1 MiB each); `vm_stat` free memory went 522 → 63 MiB while
3.7 GiB remained available and the pressure level stayed 1.

Idle CPU per clone: **p50 0.25%, max 1.4%** (instantaneous, CPU-time delta over
2 s), and `ps -axo %cpu` mean 0.4% across the 64 (max 10.8% is the lifetime
average of the youngest clone, boot burst included). No vCPU spin.

### Guest networking — `tools/net-smoke.sh`

| metric | value |
|---|---|
| DHCP lease (busybox udhcpc) | 10.0.2.15/24, router 10.0.2.2 |
| DNS via 10.0.2.3 | resolves example.com |
| HTTP / HTTPS body | 577 B / 577 B |
| 100 tiny GETs | **0.7 ms each** |
| 50 MiB download | **555.6 MiB/s** |
| host → guest forward | ok |

Load at start 2.51. A second quiet run by the lead measured 714 MiB/s, so treat
~550–715 MiB/s as the range for the userspace NAT on this hardware.

### Soak — 500 boot + 500 restore cycles (2 vCPU)

| cycles | n | failures | min | p50 | p90 | p99 | max | wall |
|---|---|---|---|---|---|---|---|---|
| boot → ping → control stop | 500 | 0 | 133.8 ms | **150.1** | 162.9 | 179.3 | 196.8 | 77 s |
| restore → ping → SIGTERM | 500 | 0 | 17.3 ms | **18.3** | 19.3 | 21.0 | 1015.6* | 19 s |

\* exactly one sample took 1.0156 s; the other 499 were ≤ 32.4 ms. A previous
soak (before the warmup) had one 1.0148 s sample too — the value tracking ~1.0 s
suggests a timeout somewhere in the guest/vsock path rather than host noise; it
is rare and still open.

Leak checks after 1000 cycles: **0** `flintvm-vmm` processes left, **0** instance
dirs, 6 socket files (three reused tag pairs; the VMM unlinks stale ones on
start), free memory 113.7 → 93.1 MiB (after cycles) → 105.3 MiB (after cleanup),
pressure normal. A control-socket stop removes its instance dir (verified in the
same run); SIGTERM also takes the clean path on this VMM.

The first restore in a soak is preceded by a **warmup** (recorded, not counted):
200–1174 ms depending on how much of the 512 MiB snapshot memory file is still
in the page cache. That was a host cache effect, not per-restore cost; this is
the historical observation behind the old 0.2–1.2 s caveat and has **not been
re-measured with prefetch**. Under the reproducible snapshot-files-evicted
condition the cold restore now measures 25–34 ms p50 (see "Cold-cache restore").

### 4-vCPU soak — 200 sequential + 4 × 16 concurrent restores

| phase | n | failures | min | p50 | p90 | p99 | max | idle CPU |
|---|---|---|---|---|---|---|---|---|
| sequential restore → ping | 200 | 0 | 17.6 ms | **18.4** | 19.4 | 22.6 | 27.6 | — |
| 4 rounds × 16 concurrent | 64 | 0 | — | 18.7–26.2 (wall) | — | — | — | max 3.4% |

Every clone answered ping (`all_pinged: true`); idle CPU per clone after each
round was p50 0.5%, max 3.4% across 64 samples. Snapshot of a 4-vCPU guest;
load at start 5.47.

### 4-vCPU snapshot, restore and fork (lane/vmm, merged with main)

Measured on the same M1 Pro with the merged lane/vmm VMM (`6b0e2fb9cf83b2d5`,
kernel `128a279a921cf965`, 512 MiB/4-vCPU guests) and the same harness/methods
as above. Each command passed the load gate (`--max-foreign 1`): **load at start
6.91 / 4.11 / 3.30**, pressure level 1, and **1 foreign `flintvm-vmm`** — the
long-lived hatchway-host production guest (idle and not touched); no zero-foreign
window was available on the shared M1, so treat these as shared-host numbers
rather than zero-foreign gate-quality.

| Phase | n | load at start | min | p50 | p90 | p99 | max | notes |
|---|---|---|---|---|---|---|---|---|
| Cold boot (4 vCPU, 512 MiB) | 50 | 6.91 | 161.5 ms | **174.3 ms** | 184.3 | 319.8 | 438.8 ms | guest uptime at pong p50 123 ms; 0 failures |
| Warm restore → pong (4 vCPU, 512 MiB) | 50 | 4.11 | 17.6 ms | **18.5 ms** | 19.6 | 25.0 | 26.5 ms | footprint p50 6.4 MiB (max 6.7); 0 failures |
| Fork 8 (4 vCPU, 512 MiB, 3 reps) | 24 clones | 3.30 | — | **35.3 ms** wall median | — | — | 188.9 ms | per-run walls 188.9, 35.3, 34.1 ms; 24/24 replied; footprint p50 6.8 MiB |

The first cold-boot sample (438.8 ms max) is a cold-host outlier; p50/p90 match
the 1–2 vCPU boot costs with four cores brought up. The snapshot used for restore
and fork had `vcpu_count: 4` in `manifest.json`.

### Multi-vCPU snapshot/restore/fork stress

`tests/stress-vcpus.py` drives the raw `flintvm-vmm` with 512 MiB Alpine guests:
per cycle it snapshots, then concurrently restores one clone and forks two more,
and verifies each clone's `nproc`, advancing `/proc/stat` non-idle counters for
every CPU (pinned per-CPU busy loops, or spawned per-CPU after an idle restore),
guest `sleep`/timer progress, and network reachability (gateway ping + HTTP).
Every VMM/control/agent operation has a timeout and the script kills its process
groups on exit.

* **1, 2, 3 and 4 vCPU, busy (one pinned spinner per vCPU) and idle (WFI at
  capture):** 30 cycles each = **240 cycles, 720 restored/forked clones, zero
  failures**, zero leftover instances/processes. 4-vCPU busy snapshot p50
  24.9 ms / restore p50 57.4 ms; 4-vCPU idle snapshot p50 29.9 ms / restore p50
  26.3 ms (shared-host load, all verification checks included).
* **After merging main** (parallel extent prefetch + idle auto-pause), re-ran
  the 4-vCPU busy and idle sets: 60 cycles, 180 clones, **zero failures**.
* **PSCI CPU_OFF:** offline `cpu3`, snapshot, restore, confirmed it stayed
  offline (`nproc` 3), then `CPU_ON` brought it back to 4 CPUs with per-CPU
  progress, timers and networking working.
* **Workspace path:** `tests/e2e-mac.sh` 36/36 passed, including a 4-vCPU
  workspace warm stop/resume with a live background process intact, `workspace
  fork`, `diff` and `pull` round trip.

## Known outliers

* **First restore after eviction**: with snapshot files evicted by the
  rootless `msync` method, parallel `MADV_WILLNEED` extent prefetch brings cold
  restores from 49–53 ms to 25–34 ms p50 (see "Cold-cache restore" above). The
  older 0.2–1.2 s figure came from soak warmups / first restores after idle
  (200–1174 ms in `c25e06b`, 0.5–1.1 s in `b93434e`, committed warmup 289.8 ms)
  and has **not been re-measured with prefetch**; it is retained only as a
  historical caveat. Single host-scheduling outliers (137–152 ms) still appear
  in p95 on this shared M1.
* **One ~1.015 s restore in 500** (twice, in two different soaks): rare, looks
  like a 1-second timeout in the guest/vsock path; medians unaffected.
* **Cold boot tail**: 1-vCPU p99 231 ms against p90 132 ms (a few host
  scheduling hiccups); a 2-vCPU run once showed 810 ms/1.4 s samples under a
  transient host stall, and a re-run was clean (max 179 ms).
* **Free-memory deltas** on this shared host are noisy; footprint and
  pressure level are the stable signals.
