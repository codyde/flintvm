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

## Results

_Status: awaiting a publishable window._ The shared Mac has been occupied for
hours by other lanes' processes (seven stuck `python3 -` processes at ~95–100%
CPU each, from `work/vmm`, `work/cli` and the lead's check dirs) on top of the
vsock spin above, so the 1-minute load has been 100–160 and the gate has not
opened. Numbers collected under that load are **not publishable** and are not
reproduced here; the JSON files keep them only if they were run with `--force`
(the report marks them `DIRTY`).

`bench/wait-quiet.sh` is parked waiting for `load < 8` and zero foreign VMMs; it
runs the full suite and the report when that happens. Re-run the command above
on a quiet machine to fill this section in.

### Expected shape (from dry runs, not publishable)

These are the numbers the harness produced while the host was at load 100–160
and are deliberately **not** presented as results — they are listed only to
signal what the distributions look like and why a quiet run is needed:

* cold boot p50 in the 220–330 ms range depending on host load;
* restore p50 25–40 ms; per-clone footprint ~6 MiB;
* 32-way fork in 0.5–1 s; 64 idle clones fit with ~400 MiB total footprint;
* 1000-cycle soak with zero failures, and, after the EVQ fix, idle clones at
  ~1% CPU instead of 70–90%.
