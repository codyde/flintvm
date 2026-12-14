# flint landing page studies

Open any numbered `index.html` directly. Each page includes its own artwork, styles and behavior. [Research notes](RESEARCH.md) cover the design references.

### 1. [Alpine field guide](1/index.html)

A woodcut-style mountain panorama and large serif type introduce the first Alpine boot.
The page reads like a field guide, with instructions beside the commands they explain.

### 2. [First prompt](2/index.html)

A phosphor-colored wordmark and switchable shell transcripts put the CLI in the foreground.
Developers can inspect actual guest output and copy a command before reading the walkthrough.

### 3. [Silicon stack](3/index.html)

An orange launch poster separates an illustrated microVM into guest, VMM and silicon.
The diagram makes the local architecture explicit; a two-column quickstart keeps the path compact.

### 4. [Sixty-four](4/index.html)

A Swiss-style grid pairs restrained typography with one blue dot per idle VM in the density benchmark.
Regroup the dots into rows of eight to see the scale of the measurement.

### 5. [Little Linux](5/index.html)

A smiling pixel computer in a pastel landscape introduces a workspace as a home for an agent.
Tactile controls and illustrated step markers make the guide approachable for a first-time VM user.

### 6. [Alpine silicon](6/index.html)

The Linux guest is a miniature landscape sitting on the VMM and Apple silicon.
Orange marks the layers and actions, while the field-guide typography carries the onboarding story.

### 7. [Fleet harbor](7/index.html)

A compact silver Mac holds a harbor of sailboats, one per guest. Change the fleet size
to compare cold boot, CLI fork, raw restore fan-out and idle memory on a quiet M1 Pro.

## Benchmark studies

[Alpine field guide](1/benchmarks/index.html) · [Silicon stack](3/benchmarks/index.html) · [Alpine silicon](6/benchmarks/index.html) · [Fleet harbor](7/benchmarks/index.html)

The charts embed measurements from [the December 14 run](../../bench/results/2026-12-14.json).
The source notes distinguish that suite from separate networking, workspace, storage and release measurements.
The 0.33 ms exec median comes from the project brief; the measured result in the README is 0.66 ms.

Full-page Chromium captures: `shots/N-desktop.png` (1440 px) and `shots/N-mobile.png` (390 px).
Benchmark pages use `shots/N-benchmarks-desktop.png` and `shots/N-benchmarks-mobile.png`.
