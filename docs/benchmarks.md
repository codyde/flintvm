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

Numbers live in `bench/results/<date>.json` and the generated report
(`bench/results/<date>.html`). The HTML is fully self-contained (inline SVG, no
external assets) and is also rendered to PNG for the feed with headless
chromium.

See the feed posts for the measured distributions and the current load
conditions; `docs/NETWORKING.md` covers the network path itself.
