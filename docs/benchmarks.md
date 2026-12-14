# flint benchmarks

Measured performance of flint microVMs on the M1 testbed. Everything here is
produced by `bench/bench.py`, which drives the real `flint-vmm` binary and the
real guest agent (`crates/flint-agent`) — no mocks, no shortcuts.

## How to run

On the Mac (the only place HVF works), from the worktree root:

```sh
# build + sign the VMM first (bench.py also signs it)
cargo build --release -p flint-vmm-bin

# everything: cold boot, restore, fork fan-out, density, network, soak
python3 bench/bench.py all

# one section, with a custom count
python3 bench/bench.py cold   --n-cold 50 --cpus 1,2
python3 bench/bench.py restore --n-restore 50
python3 bench/bench.py fork   --fork 1,2,4,8,16,32
python3 bench/bench.py density --max-clones 64
python3 bench/bench.py soak   --n-soak 500
python3 bench/bench.py net

# after the JSON exists: self-contained HTML + two 1200x900 feed cards
python3 bench/report.py bench/results/<date>.json
```

`bench.py` builds the aarch64-musl agent and a throwaway 256 MiB Alpine rootfs
with `/sbin/flint-agent` on first use (`--rebuild` forces it), stores everything
under `~/flint/work/bench` (`--work`), and writes `bench/results/<date>.json`.

## Methodology

* **Cold boot**: `flint-vmm` is spawned as a child process; *t*₀ is taken in the
  parent immediately before `Popen`, and *t*₁ is the moment the host receives a
  valid `pong` frame from the guest agent on vsock 5252 (`CONNECT 5252\n` over
  the VMM's UDS, then a length-prefixed JSON `{"op":"ping"}`). That includes
  process spawn, HVF setup, kernel boot, agent init and the vsock round trip.
  The benchmark polls every 0.5 ms; the reported guest `uptime_ms` (from the
  pong) is recorded too.
* **Restore**: one snapshot is taken of a warmed guest (agent up, 0.5 s settle),
  then each restore is a fresh `flint-vmm --restore bench` process; the same
  start→pong measurement applies.
* **Fork fan-out**: N restores of the same snapshot are spawned back to back,
  each with its own vsock/control sockets; wall time is first spawn → last pong.
  Per-clone `phys_footprint` comes from `footprint -p PID` sampled after every
  clone has replied; the host memory delta is from `vm_stat`.
* **Density**: idle restored clones are started one at a time until a clone fails
  to reply, macOS reports memory pressure above *normal*
  (`kern.memorystatus_vm_pressure_level`), or 64 clones exist. Every clone is
  stopped at the end.
* **Soak**: 500 `boot → ping → stop` and 500 `restore → ping → stop` cycles with
  the same socket paths, asserting that no VMM process of ours survives and
  counting leftover socket files, instance directories and free-memory drift.
* **Network**: `tools/net-smoke.sh` (the userspace-net acceptance test) is run and
  its DHCP/DNS/HTTP/HTTPS/latency/throughput/forward results are recorded.
* **Load**: the Mac is shared. Every section records `vm.loadavg`, the number of
  `flint-vmm` processes the benchmark did not start, and the memory-pressure
  level. Runs taken under heavy load are labelled and re-run when possible.

Nothing requires root. Guests are 512 MiB, 1–2 vCPU, unless stated.

## Results

Hardware: **Apple M1 Pro, 8 cores, 16 GiB, macOS 27.2.1 (26B131)**, guest Linux
6.1.155, flint-vmm `617e7b731aa3a744`. All guests 512 MiB, 1 vCPU unless noted.
Every section below was taken on **2026-12-14 with the shared testbed under heavy
load**: 1-min load 99–114 and 3–4 other `flint-vmm` processes. That is the honest
condition of the machine at the time (other lanes were running builds and test
VMs); treat these as numbers for a *busy* host, not a quiet one.

### Cold boot — process start → first agent pong (n=50 each)

| vCPU | min | p50 | p90 | p99 | max | mean | stdev | guest uptime at pong (p50) |
|---|---|---|---|---|---|---|---|---|
| 1 | 247.0 ms | **274.4 ms** | 324.4 | 540.6 | 543.5 | 289.4 | 55.7 | 210 ms |
| 2 | 176.2 ms | **261.2 ms** | 368.1 | 504.0 | 546.3 | 271.9 | 75.9 | 197 ms |

The guest's own `uptime_ms` at the first pong is ~200 ms, so roughly **60–75 ms
is host side** (fork/exec, HVF setup, FDT, device wiring, vCPU start) and the
rest is kernel + agent boot. 2 vCPU has a wider tail under load (more threads
competing), but its p50 is not worse.

### Restore — snapshot once, then n sequential restores → first pong

| n | min | p50 | p90 | p99 | max | clone phys_footprint p50 |
|---|---|---|---|---|---|---|
| 50 | 22.0 ms | **25.1 ms** | 32.2 | 43.8 | 49.5 | 6.1 MiB |

The VMM's own `Restore-time` (mapping + device state, no process spawn or ping)
is 6–15 ms for the same snapshot; the rest is process start and the first vsock
round trip.

### Fork fan-out — N concurrent restores of one snapshot

| N | replied | wall (first spawn → last pong) | spawn spread | footprint p50 | footprint max |
|---|---|---|---|---|---|
| 1 | 1/1 | 25.6 ms | 0.0 ms | 6.0 MiB | 6.0 |
| 2 | 2/2 | 38.0 ms | 1.0 ms | 6.05 | 6.1 |
| 4 | 4/4 | 65.9 ms | 22.5 ms | 6.4 | 6.4 |
| 8 | 8/8 | 96.0 ms | 27.6 ms | 6.45 | 6.5 |
| 16 | 16/16 | 218.4 ms | 59.2 ms | 6.45 | 6.6 |
| 32 | 32/32 | **514.2 ms** | 172.9 ms | 6.5 | 6.8 |

No failures at any size. Wall time grows roughly linearly in N (≈15 ms per
clone) and every clone costs ~6.5 MiB of physical memory: the snapshot's RAM is
mapped `MAP_PRIVATE` and untouched pages stay shared.

### Density — idle restored 512 MiB clones

64 clones (the cap) fit with **zero failures and normal memory pressure**.
Sum of per-clone `phys_footprint`: **396.6 MiB for 64 × 512 MiB guests** (~6.2
MiB each); `vm_stat` free memory went 677 → 60 MiB, but the host was already
under load from other lanes and pressure stayed at level 1. The test stops at
64 by design; the real limit was not reached on a 16 GiB machine.

### Soak — 500 boot + 500 restore cycles

| cycles | n | failures | min | p50 | p90 | p99 | max | wall |
|---|---|---|---|---|---|---|---|---|
| boot → ping → control stop | 500 | 0 | 242.6 ms | 277.4 | 300.3 | 355.2 | 433.1 | 143 s |
| restore → ping → kill | 500 | 0 | 19.1 ms | 33.2 | 43.8 | 56.0 | 92.2 | 19 s |

Leak checks after 1000 cycles:

* **0** `flint-vmm` processes left; nothing to hold fds, so no fd leak by
  construction.
* 4 socket files (the four paths the soak reuses; the VMM does not unlink its
  UDS on exit, but it removes stale ones on start).
* 500 instance dirs from the *killed* restores. A control-socket `stop` removes
  the instance dir (verified in the same run); SIGTERM cannot. `du` calls them
  16.6 GiB because each contains a 256 MiB clonefile, but `df` shows the real
  cost is **33 MiB for all 500** (shared extents). The benchmark removes them
  after measuring.
* Free memory after cleanup: 3.9 GiB available, memory-free 51%, pressure
  normal. (Swapout counters on the host are dominated by other lanes and are not
  a useful signal here.)

### Guest networking — `tools/net-smoke.sh`

| metric | value |
|---|---|
| DHCP lease (busybox udhcpc) | 10.0.2.15/24, router 10.0.2.2 |
| DNS via 10.0.2.3 | resolves example.com |
| HTTP / HTTPS body | 577 B / 577 B |
| 100 tiny GETs | 1.8 ms each |
| 50 MiB download | 178.6 MiB/s |
| host → guest forward | ok |

The lead's independent run of the same script on a quieter host measured
~500 MB/s, which is the better estimate of the network path's ceiling.

Numbers live in `bench/results/<date>.json`; the generated
`bench/results/<date>.html` is a self-contained report (inline SVG, no external
assets) and the two `card-*.html` files are 1200 px feed cards rendered with
headless chromium. `docs/NETWORKING.md` covers the network path itself.
