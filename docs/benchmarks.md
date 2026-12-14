# flint benchmarks

Performance and soak testing of flint microVMs on Apple silicon, driven by
`bench/bench.py` against the real `flint-vmm` binary and the real guest agent
(`crates/flint-agent`). No mocks.

## Testbed

| | |
|---|---|
| Machine | Apple M1 Pro, 8 cores, 16 GiB |
| OS | macOS 27.2.1 (26B131) |
| Hypervisor | Hypervisor.framework, one `flint-vmm` process per VM |
| Guest kernel | `~/flint/assets/vmlinux-flint` (Linux 6.18.67 flint build) |
| Guest agent | `crates/flint-agent`, static aarch64-musl, built by `scripts/build-agent.sh` |
| Guests | 512 MiB, 1–4 vCPU, 256 MiB Alpine ext4 rootfs |

The Mac is shared with the other flint lanes. Every run records the 1-minute
load average, the number of `flint-vmm` processes the benchmark did not start,
and the macOS memory-pressure level. **A run is only publishable if it started
with 1-min load < 8 and zero foreign `flint-vmm` processes**; the harness
enforces that with a gate and skips (rather than collects) a section otherwise.

## Published results (placeholder — owned by the bench lane)

> **PLACEHOLDER.** This table is intentionally empty. The first official
> publishable run (quiet window, load < 8, zero foreign VMMs) is filled in by
> the bench lane from `bench/report.py`; do not paste shared-host numbers here.
> Until then, README quotes the measured ranges from the RC verification with
> their conditions.

| Section | Metric | Result | n | Conditions |
|---|---|---|---|---|
| cold | host spawn → agent pong | _pending_ | | 1/2 vCPU, 512 MiB |
| run-cli | `flint run alpine -- echo hi` | _pending_ | | warm image |
| restore | restore → guest reply | _pending_ | | |
| snapshot | 2 vCPU, 512 MiB, sparse | _pending_ | | |
| fork | 4 VMs via CLI | _pending_ | | |
| exec | round trip p50 / ping p50 | _pending_ | | vsock |
| density | idle CPU per clone | _pending_ | | |
| net | guest throughput / forwards | _pending_ | | userspace IPv4 |
| soak | 500 boot/restore cycles | _pending_ | | |

## How to run

```sh
# on the Mac, from the worktree root; builds+signs the VMM, builds the agent,
# builds a throwaway Alpine rootfs with /sbin/flint-agent
python3 bench/bench.py all            # every section, gated per section
python3 bench/bench.py cold --n-cold 50 --cpus 1,2
python3 bench/bench.py restore --n-restore 50
python3 bench/bench.py fork --fork 1,2,4,8,16,32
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

* **Cold boot** — wall time from `Popen(flint-vmm)` to the first valid `pong`
  frame from the agent on vsock 5252 (`CONNECT 5252\n` on the VMM UDS, then a
  length-prefixed JSON request). The guest's own `uptime_ms` from the pong is
  recorded to separate host-side setup from guest boot. n=50 per CPU count.
* **Restore** — one snapshot of a warmed guest, then n sequential restores, same
  start→pong measurement, plus per-clone `footprint -p` `phys_footprint`.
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
instrumentation) and flintd (49–59 ms end to end).

Two cold/edge effects remain, both documented below: the *first* restore after
the snapshot's 512 MiB memory file has been evicted costs ~0.2–1.2 s of guest
page faults (the VMM is ready at ~17 ms; warm restores are 18 ms), and roughly
one restore in 500 shows a ~1.015 s first reply (suspiciously exactly 1 s: looks
like a timeout in the guest/vsock path, still open).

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
section below started with **0 foreign `flint-vmm` processes** and the 1-minute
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

Leak checks after 1000 cycles: **0** `flint-vmm` processes left, **0** instance
dirs, 6 socket files (three reused tag pairs; the VMM unlinks stale ones on
start), free memory 113.7 → 93.1 MiB (after cycles) → 105.3 MiB (after cleanup),
pressure normal. A control-socket stop removes its instance dir (verified in the
same run); SIGTERM also takes the clean path on this VMM.

The first restore in a soak is preceded by a **warmup** (recorded, not counted):
200–1174 ms depending on how much of the 512 MiB snapshot memory file is still
in the page cache. That is a host cache effect, not per-restore cost.

### 4-vCPU soak — 200 sequential + 4 × 16 concurrent restores

| phase | n | failures | min | p50 | p90 | p99 | max | idle CPU |
|---|---|---|---|---|---|---|---|---|
| sequential restore → ping | 200 | 0 | 17.6 ms | **18.4** | 19.4 | 22.6 | 27.6 | — |
| 4 rounds × 16 concurrent | 64 | 0 | — | 18.7–26.2 (wall) | — | — | — | max 3.4% |

Every clone answered ping (`all_pinged: true`); idle CPU per clone after each
round was p50 0.5%, max 3.4% across 64 samples. Snapshot of a 4-vCPU guest;
load at start 5.47.

## Known outliers

* **First restore after eviction**: 0.2–1.2 s, guest page faults on the snapshot
  memory file; measured as a warmup before the soak and excluded from its
  distribution.
* **One ~1.015 s restore in 500** (twice, in two different soaks): rare, looks
  like a 1-second timeout in the guest/vsock path; medians unaffected.
* **Cold boot tail**: 1-vCPU p99 231 ms against p90 132 ms (a few host
  scheduling hiccups); a 2-vCPU run once showed 810 ms/1.4 s samples under a
  transient host stall, and a re-run was clean (max 179 ms).
* **Free-memory deltas** on this shared host are noisy; footprint and
  pressure level are the stable signals.
