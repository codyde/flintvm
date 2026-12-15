# bench/results

Generated output. Files are `<date>.json` (raw measurements + environment and
per-section load), `<date>.html` (self-contained report, inline SVG) and
`card-boot.html` / `card-scale.html` (1200 px feed cards).

**Every committed result must come from a run that started with a 1-minute load
below 8 and zero foreign `flintvm-vmm` processes.** `bench.py` refuses to run a
section otherwise (it skips it) unless `--force` is given, and `--force` results
are tagged `dirty` and carry a red banner in the report.

A run collected on a busy shared host is not a result. The first publishable
dataset will be committed here once the testbed is quiet; see
`docs/benchmarks.md` for the current status.
