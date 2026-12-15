# bench/

Performance and soak benchmarks for flintvm. See [docs/benchmarks.md](../docs/benchmarks.md)
for the methodology and results.

```sh
cargo build --release -p flint-vmm-bin          # bench.py also codesigns it
python3 bench/bench.py all                      # cold, restore, fork, density, net, soak
python3 bench/bench.py cold --n-cold 50 --cpus 1,2
python3 bench/bench.py coldrestore --cpus 1,2,4 --mem 512 \
  --n-restore 20 --n-cold-restore 20 --cold-fork 8 --fork-reps 10
python3 bench/report.py bench/results/<date>.json
```

`coldrestore` evicts the snapshot files with `msync(MS_INVALIDATE)` on a
`PROT_READ | MAP_SHARED` mapping (no sudo) before each cold restore and verifies
zero resident `memory.bin` pages with `mincore`.

`bench.py` is Python-3-stdlib only and must run on the Mac (HVF). It builds the
static aarch64-musl guest agent and a throwaway Alpine rootfs with
`/sbin/flint-agent`, drives `flintvm-vmm` directly with absolute paths, and measures
to the first agent `pong` on vsock 5252. Results are JSON in `results/`
(mirrored to `~/flint/work/bench/results/` so a worktree sync cannot lose them);
`report.py` turns them into self-contained HTML with inline SVG charts, plus two
1200 px feed cards. Render those to PNG with headless chromium:

```sh
chromium --headless=new --hide-scrollbars --window-size=1200,1500 \
  --screenshot=boot.png file://$PWD/bench/results/card-boot.html
```
