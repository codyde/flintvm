# Production copy check · 14 December 2026

Scope: `index.html` and `benchmarks/index.html`, including FAQ, fleet illustration, metadata,
copy buttons and chart downloads. Counts are inventory rows, not individual data points.
Each row covers the sentences, flags, numbers and output in that block. Repeated metadata,
footers, chart labels and accessible versions share evidence. Changed means revised and
checked against the cited evidence; removed records the old claim. Instructional step
numbers and graph axes are presentation, not additional observations.

## Launch copy · 28 December 2026

This section supersedes the matching rows below. "Run" means the published 0.3.11
binaries, on an M5 Max with macOS 27.2, in a separate data directory.

| Area | Status | Current copy | Evidence |
|---|---|---|---|
| Hero lead, title, descriptions | changed | Firecracker-style microVMs for agents; one Mac into many isolated Linux VMs; fast boots; snapshots, forks and rebuilds (restores from a snapshot) in milliseconds. | "Style": flintvm does not contain Firecracker (README, comparison). `docs/benchmarks.md`; run: boots 129–151 ms, fork 20 ms on an M5 Max. |
| Hero loop | changed | The 64-VM wave is now two `fork store -n 32` steps. | The CLI accepts `-n` 1 to 32 and rejected 64. |
| Fleet caption, Room for a fleet | added | 60% of memory by default; 19 VMs at 512 MiB on 16 GB. | `default_budget_mib(16384)` = 9,830 MiB; 9,830 / 512 = 19. Run: forks count at full size. |
| H36 | changed | An agent can work in each fork by name. | Run: MCP `workspace_exec` on a fork returned its file. |
| H15, B-restore | changed | Cold-cache figure removed from `/`; `/benchmarks/` gives 25–34 ms with its conditions and keeps the older 0.2–1.2 s. | `docs/benchmarks.md`, Cold-cache restore. |
| Edit files live | changed | The `agent` user can read a mount but not write to it. | Run: `touch` in a mounted `/work` was denied. |
| Network access | changed | The default is `full,host:none`: no access to the Mac's `localhost`. `host:PORT` opens one port at `10.0.2.2`. **Needs 0.4.0.** | `DEFAULT_NET`; run: default, `host:PORT` and `full` against a loopback-only server. |
| Drive it yourself, or let your agent | added | Terminal, Claude Code and `mcpServers` setup. Replaces "Connect an agent" (H29, H30). | Run: `flintvm mcp` answered `initialize` and `tools/list` with the workspace and VM tools. Not tested inside Cursor or Claude Desktop. |
| Address | changed | `flintvm.buildwithcode.io` in the installer, canonical and preview links. | Run: pages, installer, plugin index and the 0.3.11 tarball were served from it. |
| From one VM to a fleet, benchmarks page, Upgrading from flint 0.1 | removed | `/benchmarks/` redirects to `/`. | Editorial. |
| Version labels | changed | v0.4.1 on `/` and `/benchmarks/`. The measurements are unchanged. | `Cargo.toml`. |

## flintvm 0.2.0 · 14 December 2026

flint was renamed to flintvm in 0.2.0. This section supersedes the version labels,
command names, vCPU limit and download size in the sections below. Commands and flags
were checked against `docs/CLI.md` on `main` at `040f2fe`; nothing below was rerun on
0.2.0, so the earlier run evidence (I, A, F, L, M, N, W, D) still describes 0.1.3 with
the old command names.

| Area | Status | Current copy | Evidence |
|---|---|---|---|
| Names | changed | Every shown command is `flintvm …` (9 copy blocks on `/`; the other 3 are the installer twice and `read -r trial`; 11 hero-loop captions, 2 status-card titles, `flintvm doctor`, `flintvm net log demo`). MCP registration is `claude mcp add flintvm -- flintvm mcp`. Prose, `<title>`, meta description, `og:site_name`, wordmarks and the `FLINTVM / VM ARRAY` lid label say flintvm. Headline and social titles unchanged. | `CHANGELOG.md` 0.2.0 rename table; `docs/CLI.md` Commands and MCP server (`claude mcp add flintvm -- flintvm mcp`). All shown flags are still listed for 0.2.0. |
| Copy buttons | checked | 13 buttons (12 on `/`, 1 on `/benchmarks/`). Each copies its sibling `<code>` `textContent`, so copied text equals displayed text. Install URL unchanged. | Page script; extracted every code/button pair. |
| Kept `flint` strings | kept | `Linux … 6.18.67-flint` (sample `uname`, benchmark testbed): the kernel still sets `CONFIG_LOCALVERSION="-flint"`. `flint-example.txt`: a file the example creates, matching run F. `flint-benchmarks-2026-12-14.json`: name of the historical data download. `flint.hatchway.run`: unchanged domain. “Upgrading from flint 0.1?”: names the old release. | `images/kernel/config-flint-aarch64`; CHANGELOG “install URL” kept. |
| H01, B01 | changed | `v0.2.0` nav badge on both pages | Live `/dist/latest` = `0.2.0`. |
| H35 | changed | The v0.2.0 download is about 26 MiB … installs under `~/.flintvm` | `/dist/v0.2.0/flintvm-0.2.0-darwin-arm64.tar.gz` content-length 27,246,660 B = 25.98 MiB; `docs/CLI.md` Files. |
| H32 | changed | Snapshots, forks and warm stops support up to 4 vCPUs. Add `--publish 8081+:3000` to a fork to give each clone its own host port. | `docs/workspaces.md` (4 vCPUs, 5+ refused); `docs/CLI.md` `snapshot`, `fork` and `workspace fork` rows (`HOST+:GUEST`, clone i gets `8081+i`). |
| H33 | changed | Added: run `flintvm network create app` and start each VM with `--network app` to reach each other by name. | `docs/CLI.md` `network create` row and Quick start; `docs/NETWORKING.md`. |
| H37 | changed | Added: `--idle` works on any VM, including `flintvm run` and forks. | `docs/CLI.md` `run`/`fork` `--idle`, “Idle handling (all VMs)”. |
| H38 | changed | Added: `flintvm run -d postgres:17-alpine` runs the image’s own command in the background. | `docs/CLI.md` `run -d` service path (Entrypoint + Cmd). The documented example also passes `-e POSTGRES_PASSWORD=…`; the copy claims only that the image command runs. |
| FAQ (new) | added | Upgrading from flint 0.1? Re-run the installer; your data moves to `~/.flintvm` automatically. | `CHANGELOG.md` “Migrating from 0.1”; `docs/getting-started.md` “Upgrading from flint 0.1”; `install.sh` runs `flintvm migrate`. |
| H36 | kept | “MCP execution by fork name failed in our v0.1.3 test.” Historical test result; not retested on 0.2.0 and no fix is listed in the 0.2.0 changelog. | M. |
| B02 | kept | “measurements from before v0.1.3”: still true. | J. |
| B-four | changed | “These runs predate flintvm 0.2.0, which supports snapshots, forks and warm stops with up to 4 vCPUs.” Replaces the 2-vCPU 0.1 limit. The soak4 data is unchanged and is still a VMM test. | `docs/workspaces.md`; CHANGELOG 0.2.0. |
| Hero loop | note | Idle auto-pause now applies to any VM with `--idle`, but in the illustration only the 8 workspaces are created with `--idle 1800`, so only they pause. Status-card workspaces (1–2 vCPUs) are within the 4-vCPU limit. | `docs/CLI.md` Idle handling. |

## Fleet illustration and removals · v0.1.3

This update supersedes the historical inventory and research notes below.

| Area | Status | Current behavior |
|---|---|---|
| H04, B03 | removed | Dropped the requirements/version line from both install boxes. Requirements remain in the FAQ. |
| H05 | removed | Dropped the sentence about the bare CLI’s three-command quickstart. |
| G1, G8, G32, G64 | removed | Removed the size buttons and the entire dynamic measurement band, including its benchmark link. The navigation still links to Benchmarks. |
| Meta / hero | superseded | The plain 1 → 128 count-up was replaced by the primitives loop below. |
| Motion | changed | Static frame (64 lit tiles, `warm` flag, no fork lines) for reduced motion. The loop holds off-screen, in a hidden tab and while a card is open. |

## Hero primitives loop and status cards · 14 December 2026

The hero is an illustration, not a measurement. The visible label is a terminal line
(`vm_count: N  op: …`) above the illustrated command. Neither line shows a time or
throughput figure. The graphic’s accessible name says *Illustrative animation … not a
measurement*. The measured density test stops at 64 idle clones and parallel restore
at 32 guests. Counts above 64 have no number attached anywhere on the page.

| Step (≈20.4 s loop) | vm_count | Visual | Command shown | Source |
|---|---|---|---|---|
| run | 0 → 1 | centre tile flickers on (boot) | `flint run -d --name app --net llm agent` | `docs/CLI.md` `run` flags (`-d`, `--name`, `--net`); `flint run agent` builds the bundled image |
| snapshot | 1 | white flash, dashed outline, `◇ snapshot warm` flag (this step only) | `flint snapshot app --name warm` | `docs/CLI.md` `snapshot NAME [--name S]`; `docs/demo.md` |
| fork | 1 → 8 | lines from the `warm` tile, ripple | `flint fork warm -n 7` | `docs/CLI.md` `fork SOURCE [-n N]`; `docs/demo.md` `flint fork clean -n 8` |
| create | 8 → 16 | 8 scattered tiles flicker on, no parent lines | `flint workspace create blog --idle 1800 ×8` | `docs/CLI.md` `workspace create NAME … [--idle SECS]` |
| fork ×3 | 16 → 32 → 64 → 128 | faster ripples, all lines from `warm` | `flint fork warm -n 16 / 32 / 64` | as above; 7+16+32+64 = 119 forks |
| idle-pause | 128 | the 8 workspaces go dark with an orange outline | `flint ls --filter paused` | `docs/CLI.md` `ls --filter paused`; idle handling pauses **workspaces** (`--idle`, `FLINT_IDLE_PAUSE_SECS`), so only the workspace tiles pause. Forks don’t. |
| rm | 128 → 9 → 1 → 0 | reverse ripple, edges in | `flint rm -f quiet-gecko brave-ibex …`, `flint workspace rm blog ×8`, `flint rm -f app` | `docs/CLI.md` `rm [-f]`, `workspace rm NAME` |

Operation flags (revision, same day): the old `◇ warm` flag that stayed on the source tile
is gone. Each step now flags the tiles it is acting on, only during that step, and fades
on exit. The flags use the same glyph and colour as the `op:` label: `◆ run`, `◇ snapshot
warm`, `+ create`, `⑂ fork`, `‖ paused`, `✕ rm`.

| Step | Flagged tiles |
|---|---|
| run / snapshot | the `app` tile, while it boots or is captured (dashed capture outline and flash during snapshot only) |
| create | up to 5 of the 8 new workspaces, spread around the lid, from each one’s boot to the end of the step |
| fork | up to 4–5 tiles on the leading edge of each wave, spread by angle, until the next step. During the fork steps a label-free dot marks `warm` as the origin of the parent lines |
| idle-pause | up to 5 of the 8 workspaces as each pauses. Forks are never flagged paused |
| rm | removal flags ride the reverse ripple through four rings, inward; then each workspace as it is removed; then `app` |

Each label opens up-right, up-left, down-right or down-left, whichever first keeps the whole label inside the lid’s inner outline. All 47 scheduled flags fit; 14 flip, including the top-edge fork and the edge rm flags. There are at most 6 flags at once (fixed node pool). A flag waits if its label would
overlap one already showing. Opacity is driven by the loop clock, so flags freeze with the
loop (hover, focus, off-screen, hidden tab). Reduced motion hides the flags; the still
frame keeps the `warm` origin dot. Checked in Chromium over CDP, in real time on desktop
1440 and mobile 390. Every visible flag’s tile was in the matching state (create → booting,
paused → paused, rm → being removed). Hover, keyboard and tap cards still hold the loop.
There were no console errors.

Status cards (hover, focus or tap a lit tile; the loop holds while one is open):

- Title is `$ flint inspect NAME` for VMs, `$ flint workspace inspect NAME` for workspaces (both commands exist; `docs/CLI.md`). Fields are illustrative sample values, not live output.
- `ip 10.0.2.15` on every card: each guest gets the same user-mode address (`docs/NETWORKING.md` table, Guest `10.0.2.15/24`).
- Forks show image `agent`, `2 vCPU · 512 MiB`, net `llm`, parent `snapshot warm ← app`. Forks restore with the snapshot’s CPU/memory (`docs/CLI.md` fork row) and its net policy (`crates/flintd/src/manager.rs`, `snap.net`). 512 MiB matches the run banner in `docs/demo.md`.
- Workspaces vary image/net within documented limits: ≤2 vCPUs (`docs/workspaces.md`), policies `full`, `dev`, `none`, `allow:…` (`docs/NETWORKING.md`). `none` still serves through a configured forward, as the How it works copy says. `docker:27-dind` uses 1 GiB, as in `docs/demo.md`.
- “doing” lines are jokes: 41 fork lines plus 8 workspace lines and 1 for `app`. They don’t name real people, companies or sites, carry no performance claims and include no timings. Names are adjective-animal pairs like flint’s generated names (`docs/demo.md`).
- Accessibility: roving tabindex over lit tiles (Tab enters, arrows move, Home returns to the first, Enter reopens, Escape closes and resumes); each tile has `aria-label="VM NAME"` and `aria-describedby` pointing at the card. The terminal label is `aria-hidden` so it isn’t announced every phase; the graphic’s description summarises the loop.
- Reviewed in Chromium with real-time CDP captures: desktop 1440 and mobile 390 at each step, hover/keyboard/tap cards, Escape, pause/resume, reduced motion (static 64, no rAF) and a full loop without console errors.

Social card `og.png` (1200×630; source `concepts/og-card.html`): logo, *A fleet of VMs in your Mac.*, *Linux microVMs for coding agents on Apple silicon.*, the same machine with 64 lit tiles, plus `vm_count: 64 op: ⑂ fork`. Revised to the page’s glyphs: the label-free `warm` origin dot replaces the old `◇ warm` flag. This replaces the old *Mac mini* headline. The og:image alt text was updated to match.
| H34 | changed | Retained the v0.1.3 confirmation requirement and explicit override from `main` (`fcf7c2b`). The earlier best-effort cleanup note below describes the previous release. |

## Research corrections · 14 December 2026

These entries supersede the corresponding text in the original run inventory below.
Reviewed against `main` at `665d6b6`, *Flint market positioning and name* and its
originality, local Mac, agent sandbox and naming notes. The original run counts
describe that audit, not new M1 runs. Commands and terminal output match `main`.

| Area | Correction | Evidence |
|---|---|---|
| H01, H04, H06, B01, B03 | The public feed now selects 0.1.3. Removed the obsolete older-release/Homebrew warning; kept the current-terminal PATH instruction. | Live `/dist/latest`, `/install.sh` and I below. |
| H31–32, H39, B02 | Replaced implied VMM authorship with Vadim Likholetov’s ignition and its libkrun-derived HVF backend. Distinguished flint’s kernel **build**, guest agent, CLI/daemon, workspaces and userspace networking. | `NOTICE`, ignition import `880913e`, `README.md`. |
| How it works, both footers | Expanded credits to cover ignition, libkrun, Firecracker ARM64 kernel configuration lineage, rust-vmm, smoltcp and GPL-2.0 Linux/e2fsprogs tools. Kept flint’s Apache-2.0 label separate. Footer text wraps on small screens. | `images/kernel/README.md`, `Cargo.lock`, `scripts/build-e2fsprogs.sh`, `LICENSE`, `NOTICE`. |
| G1/8/32/64, H15–17, B02 | Identified the results as the project’s own measurements on one M1 Pro, not independent testing or Mac mini results. | J below, `docs/benchmarks.md` testbed. |
| G1, H15, B-boot, B-restore | Cold boot medians: 122.13 → 122 ms at 1 vCPU; 151.03 → 151 ms at 2. Compare 18.85 → 18.9 ms warm page-cache restore with the latter at 512 MiB, 50 trials each. Placed separate 0.2–1.2 s cold-cache observations beside warm timings. | J: `cold-1cpu`, `cold-2cpu`, `restore`; cache caveat in `docs/benchmarks.md`. |
| G32, H16–17, B-fork | 115.4 ms is median raw VMM wall time across three batches of 32 from an existing snapshot, ending at last guest reply. Excludes capture, workspace orchestration and coding-agent startup. Separate eight-VM CLI range retained. | J: `fork.results`, `bench/bench.py`, `docs/snapshots-and-forks.md`. |
| G64, B-density | 395.5 MiB is the sum of 64 idle clone footprints, not total host memory or active workload demand. Corrected initial and interactive text. | J: `density.sum_footprint_mib`, `density.points`. |
| H32, B-four | Snapshot, fork and warm stop limit: 2 vCPUs in 0.1. Four-vCPU soak is a VMM experiment, not workspace support. | `crates/flintd/src/manager.rs`, `docs/workspaces.md`, J: `soak4`. |
| FAQ after H37 | Limited locked-screen restore to the project’s test guest with HVF-backed snapshot files, distinct from Virtualization.framework saves. No logged-out or end-to-end agent inference. | Report’s locked-screen probe discussion and `docs/snapshots-and-forks.md`; not rerun here. |
| H27, H31 | Separate VMs for trusted developers’ agents, not a hostile tenancy boundary. Writable mounts expose the host directory; guest permissions still matter. | `SECURITY.md`, `docs/virtio-fs.md`, L below. |
| H33, B-network | Clarified default public egress, LAN/metadata blocks, domain rules using DNS-learned IPs and shared-IP limits. Outbound blocking doesn’t disable configured forwards. | `docs/NETWORKING.md`, N below. |
| H34 | Replaced blanket fork inheritance language with best-effort managed-secret removal from agent environment and `/run/secrets`. Capture can continue after failure; processes may retain copies. RAM and disk snapshots are plaintext. | `crates/flintd/src/{workspace,manager}.rs`, `SECURITY.md`. N tests one success path, not fail-closed behavior. |

Reviewed the hero, metadata, Docker FAQ and workflow against the market notes.
No exclusivity, comparative speed, cloud cost, code residency or unattended CI
claims were needed. Docker examples describe image compatibility, not a comparison
with Docker Sandboxes. Local memory forks also exist in smolvm and microsandbox.

## Release and sources

- **I — install.** Apple M1 Pro, macOS 27.2.1, fresh temporary HOME, `env -i`, zsh,
  PATH `/usr/bin:/bin:/usr/sbin:/sbin`, no sudo or Homebrew on PATH. Host Git available.
  Used release lane `flint-0.1.3-darwin-arm64.tar.gz` (26,521,709 bytes, SHA-256
  `245daefa21bb0d389d3f965579ec7ef1a0a4a195a627a65ada6e90b625c4d040`).
  `FLINT_INSTALL_FROM="$RELEASE/dist/flint-0.1.3-darwin-arm64.tar.gz" sh install.sh`;
  sourced the generated `.zshrc`. Confirmed version, bare `flint`, `flint doctor`,
  `zsh -ic 'command -v flint'`, tool files and Hypervisor.framework linkage.
  In a second fresh HOME ran the exact public curl pipeline with `FLINT_INSTALL_FROM`
  exported to that same archive. At audit time the public script printed manual PATH
  steps and its distribution feed still selected 0.1.1. This does **not** verify a
  default public download of 0.1.3. The release installer added PATH automatically.
- **A — agent.** Fresh one-commit Git repo. Alpine ran first, then demo creation.
  First build printed named steps 4–9 of 15; elapsed 2:47.30 including checkout.
  `workspace exec` verified Git, Node, Python, uv, Claude Code, Codex and opencode
  versions. Opened the shell before forking and repeated with a PTY to confirm `/work`,
  user `agent` and file `sample`. Cached `flint pull agent` returned ready.
- **F — forks.** Ran the page commands twice with different generated names. The diff
  contained `+hello`; `git show result-1:flint-example.txt` returned `hello` and
  `git status --porcelain` stayed empty. The original demo lacked the new file.
- **L — live files.** `flint workspace create web --image agent --mount .:/work`
  mounted a root-owned directory but refused creation as agent. Retested with Alpine;
  read `guest` on host and `host` in guest.
- **M — MCP.** Ran Claude registration in disposable guest config. Separately sent
  initialize and tools/list to Mac `flint mcp` (0.1.3): workspace_create, workspace_exec,
  workspace_read_file, workspace_write_file, workspace_fork, workspace_diff,
  workspace_pull, workspace_rm. Created checkmcp, forked mcptrial; workspace_exec
  returned `no workspace named "mcptrial" (HTTP 404)`. Parent exec, diff and pull
  succeeded; `git show result-mcp:sample` contained `mcptest`. No model calls.
- **N — policies.** Ran `flint workspace create development --image agent --net dev`,
  `flint workspace create limited --image agent --net allow:github.com,pypi.org` and
  `flint workspace create offline --image agent --net none --secret KEY=@file --idle 1800`.
  GitHub and PyPI resolved on dev, limited and demo. dev denied api.openai.com;
  demo allowed it, denied example.org, and logged both. limited denied example.org.
  Offline lookup failed; net log was unavailable there. A dummy KEY matched the file
  in exec and was absent in a new exec on a default fork. No real credentials used.
- **W — resume.** `sleep` PID 137 survived demo stop/start (89 ms start here).
  JSON inspect on a separate Alpine workspace confirmed idle_secs 1800; tested actual
  pause and exec resume using `--idle 1`, not a 30-minute wait.
- **D — images.** Ran Docker Hub Alpine and `ghcr.io/astral-sh/uv:latest` (`/uv --version`).
  In `docker:27-dind` an immediate request failed. After `dockerd` was ready,
  `docker run --rm hello-world` returned `Hello from Docker!`.
- **J — measurements.** `bench/results/2026-12-14.json` under `runs`, `bench/bench.py`,
  and `docs/benchmarks.md`. All 11 chart series sets and associated tables checked,
  including all 1,350 individual timing samples in run order (100 boot, 50 restore,
  1,000 soak, 200 four-vCPU). Indexed series rows below cover every sample by reference
  rather than duplicating those arrays. Separate tests use the named docs, not new
  performance claims about 0.1.3. Documentation paths are relative to `docs/` on
  main at `ddee709`. License and acknowledgements use repository root files.

Cleanup: removed forks, workspaces and guests; `flint ls` reported no VMs. Stopped the
isolated daemon, checked its PID and removed the temporary tree including both homes.

## Inventory

verified-by-running: 17 · verified-in-benchmark-data: 35 · changed: 30 · removed: 9

| ID | Status | Copy or values | Evidence |
|---|---|---|---|
| H01 | changed | v0.1.3 | I · flint --version and doctor; preview build, not a public release assertion. |
| H02 | verified-by-running | Give each coding agent its own Linux microVM. Fork a workspace, try ideas in parallel and pull the best result back as a Git branch. | F · Four running task- VMs. Host and parent unchanged; git show result-1:flint-example.txt returned hello. |
| H03 | verified-by-running | `curl -fsSL https://flint.hatchway.run/install.sh \| sh` | I · Both installers verified SHA-256. Public script fetched with a local archive override; see release caveat. |
| H04 | changed | Apple silicon · macOS 15+ · No sudo / v0.1.3 preview · Check the installed version before continuing. | I · installer checks, doctor and getting-started.md Requirements. Tested M1 Pro, not every model. |
| G1 | verified-in-benchmark-data | 1 · M1 Pro · 512 MiB per guest · 122 ms · 1 vCPU, cold boot to first guest reply. A 2-vCPU warm restore took 18.9 ms to first reply. Both are medians of 50 runs. | J · cold-1cpu.stats.p50 122.13 → 122; restore.stats.p50 18.85 → 18.9; fork.results[n=32].wall_ms 115.4; density.idle_cpu_pct.p50. CLI range: snapshots-and-forks.md and demo.md, not raw VMM. |
| G8 | verified-in-benchmark-data | 8 · M1 Pro · 512 MiB per guest · ~110–130 ms · 8 VMs forked from a single snapshot through the CLI, including command-line overhead. | J · cold-1cpu.stats.p50 122.13 → 122; restore.stats.p50 18.85 → 18.9; fork.results[n=32].wall_ms 115.4; density.idle_cpu_pct.p50. CLI range: snapshots-and-forks.md and demo.md, not raw VMM. |
| G32 | verified-in-benchmark-data | 32 · M1 Pro · 512 MiB per guest · 115.4 ms · 32 parallel restores from one snapshot. Median of 3 runs to the last reply, raw VMM. | J · cold-1cpu.stats.p50 122.13 → 122; restore.stats.p50 18.85 → 18.9; fork.results[n=32].wall_ms 115.4; density.idle_cpu_pct.p50. CLI range: snapshots-and-forks.md and demo.md, not raw VMM. |
| G64 | verified-in-benchmark-data | 64 · M1 Pro · 512 MiB per guest · 395.5 MiB · 64 idle Linux VMs, each with 512 MiB of RAM. Copy-on-write keeps the physical footprint near 6 MiB per VM. | J · density.sum_footprint_mib / 64 = 6.18 MiB. snapshots-and-forks.md: shared clean pages. |
| H05 | changed | On v0.1.3, run flint without arguments for a three-command quickstart in your terminal. | I · bare CLI printed doctor, run and workspace create examples. |
| H06 | changed | 1. Install flint · The installer downloads the latest public release. If it’s older than v0.1.3, these steps may differ and you may need Homebrew. The v0.1.3 installer adds flint to your PATH for new terminals. To keep using this one, paste the final command it prints. | I · new interactive zsh resolved ~/.flint/bin/flint; public script printed manual setup. ftue-audit.md describes older dependency. |
| H07 | verified-by-running | `curl -fsSL https://flint.hatchway.run/install.sh \| sh` | I · Both installers verified SHA-256. Public script fetched with a local archive override; see release caveat. |
| H08 | changed | 2. Boot Linux · You’ll need internet access to pull Alpine. Look for aarch64 Linux. If something looks off, run flint doctor. | I · first pull downloaded Alpine; flint doctor passed all 10 checks. |
| H09 | verified-by-running | `flint run alpine -- uname -a` | I · guest uname, aarch64; image prepared on first use. |
| H10 | changed | `…`<br>`Linux demo-host 6.18.67-flint #1 SMP 2024-01-01 00:00:00 UTC aarch64 Linux`<br>`…` | I · captured stdout; replaced random hostname only. Ellipses omit setup and teardown. |
| H11 | changed | 3. Bring your repo · On your Mac, start in a Git repo with at least one commit. flint copies it to /work. The one-time agent build needs internet access and about 3 GB of disk space. Allow about 2½ minutes on an M1 Pro. Progress updates appear between steps. | A · getting-started.md + ftue-audit.md: 2–3 min, ~3 GB. Observed 2:47.30. Git checkout contained sample=base. |
| H12 | verified-by-running | `flint workspace create demo --image agent --repo . --net llm` | A · demo ready, agent image, 2 vCPU, 512 MiB, llm. |
| H13 | changed | 4. Open a shell · The shell opens in /work as the agent user. Claude Code, Codex and opencode are installed. Bring your own login or API key. Type exit to return to your Mac before forking. | A · PTY pwd, id -un, cat sample, exit; all three version probes. Credentials are user supplied; no paid calls. |
| H14 | verified-by-running | `flint workspace shell demo` | A · PTY exited 0. |
| H15 | verified-in-benchmark-data | 122 ms · Cold boot to guest reply, 1 vCPU, p50 · 18.9 ms · Warm restore to guest reply, 2 vCPUs, p50 | J · cold-1cpu.stats.p50 122.13 → 122; restore.stats.p50 18.85 → 18.9; fork.results[n=32].wall_ms 115.4; density.idle_cpu_pct.p50. CLI range: snapshots-and-forks.md and demo.md, not raw VMM. |
| H16 | verified-in-benchmark-data | ~110–130 ms · Fork 8 VMs through the CLI · 115.4 ms · Restore 32 VMs in parallel, raw VMM, p50 | J · cold-1cpu.stats.p50 122.13 → 122; restore.stats.p50 18.85 → 18.9; fork.results[n=32].wall_ms 115.4; density.idle_cpu_pct.p50. CLI range: snapshots-and-forks.md and demo.md, not raw VMM. |
| H17 | changed | M1 Pro, 512 MiB per VM. Boot and restore: 50 runs each. Parallel restore: 3 runs. The CLI range comes from a separate test. Across 16 idle clones sampled for two seconds, median CPU use was 0.25%. Explore the measurements → | J · cold-1cpu.stats.p50 122.13 → 122; restore.stats.p50 18.85 → 18.9; fork.results[n=32].wall_ms 115.4; density.idle_cpu_pct.p50. CLI range: snapshots-and-forks.md and demo.md, not raw VMM. |
| H18 | changed | 1. Try four approaches · Run these commands on your Mac in the same repo. Each fork starts with its own copy of the workspace. Pick one of the four names it prints. | F · Four running task- VMs. Host and parent unchanged; git show result-1:flint-example.txt returned hello. |
| H19 | verified-by-running | `flint workspace fork demo -n 4 --name-prefix task-` | F · Four running task- VMs. Host and parent unchanged; git show result-1:flint-example.txt returned hello. |
| H20 | changed | 2. Compare the changes · Run the first command, paste your chosen fork name and press Return. Then copy the next block. This example creates a file in that fork and shows the diff against the starting commit. | F · Four running task- VMs. Host and parent unchanged; git show result-1:flint-example.txt returned hello. |
| H21 | verified-by-running | `read -r trial` | F · zsh read from captured fork list rather than interactive paste. |
| H22 | verified-by-running | `flint workspace exec "$trial" -- sh -c 'cd /work && echo hello > flint-example.txt'`<br>`flint workspace diff "$trial"` | F · Four running task- VMs. Host and parent unchanged; git show result-1:flint-example.txt returned hello. |
| H23 | changed | 3. Keep the best one · Stay in the same terminal. Pull the change into a new branch named result-1. Your current working tree stays untouched. | F · Four running task- VMs. Host and parent unchanged; git show result-1:flint-example.txt returned hello. |
| H24 | verified-by-running | `flint workspace pull "$trial" --branch result-1` | F · Four running task- VMs. Host and parent unchanged; git show result-1:flint-example.txt returned hello. |
| H25 | changed | Prebuild the agent image · You can build the agent image before creating a workspace. It includes Node.js, Python, uv and Git. If you followed the quickstart, this reuses the cached image. | A · guest version probes, build steps, getting-started.md Agent workspaces. |
| H26 | verified-by-running | `flint pull agent` | A · cached agent ready, 12 GiB logical; no rebuild. |
| H27 | changed | Edit files live · Share the current folder with Alpine through virtio-fs. Guest writes change your Mac’s files. On our test directory the non-root agent user could read the mount but couldn’t write to it. | L · agent write failed on 0755; Alpine bidirectional test passed. virtio-fs.md ownership. |
| H28 | verified-by-running | `flint workspace create web --image alpine --mount .:/work` | L · vol0 type virtiofs; guest and host read each other’s writes. |
| H29 | changed | Connect an agent · With Claude Code and flint on your Mac’s PATH, register flint mcp as a stdio server. Run this on the Mac, not in the guest. | M · registration and stdio tested independently, not a host Claude session. |
| H30 | verified-by-running | `claude mcp add flint -- flint mcp` | M · exact registration with guest Claude CLI in temporary config. |
| H31 | verified-by-running | A VM per workspace · Each workspace has its own Linux kernel and disk. Apple’s Hypervisor.framework runs the VM through flint’s Rust virtual machine monitor (VMM). | A/F · guest uname, independent forks, doctor entitlement, otool -L flint-vmm; faq.md + crates/flint-vmm. |
| H32 | verified-in-benchmark-data | Copy-on-write forks · flint ships its own kernel and guest agent. Forks start from a snapshot and share unchanged memory pages until a guest writes to them. | J · density; snapshots-and-forks.md MAP_PRIVATE; I · doctor kernel and agent. |
| H33 | verified-by-running | Network access · At creation, use --net dev for Git hosts and registries, --net llm to add model APIs, or --net none to block outbound access. For a custom list, try --net allow:github.com,pypi.org. See demo’s decisions with flint net log demo. | N · DNS probes and flint net log demo; NETWORKING.md Egress policy. |
| H34 | changed | Secret handling · Add --secret KEY=@file at creation to read a local file named file into the guest environment as KEY. Keep the file outside your repo. New commands in forks don’t inherit it by default. Running processes can retain secrets in memory. | N · dummy file, KEY equality check; fork lacked KEY. CLI.md Secrets covers preexisting process memory. |
| H35 | changed | You need Apple silicon, macOS 15 or newer and internet access. The v0.1.3 download is about 25 MiB, plus images. It installs under ~/.flint and bundles the ext4 tools. No Homebrew, sudo or Docker Desktop needed. Repo operations require Git on your Mac. | I · 25,900 KiB in ftue-audit.md ≈ 25.3 MiB. getting-started.md Requirements; bundled mke2fs and debugfs present. |
| H36 | changed | Yes. With flint mcp, an agent can create a workspace, run commands there, review diffs and pull a branch. It can create forks too. Use the CLI to run commands on forks: MCP execution by fork name failed in our v0.1.3 test. | M · successful parent RPCs, HTTP 404 on fork exec. |
| H37 | changed | Run flint workspace stop demo, then flint workspace start demo. A warm resume kept our running process alive. To pause after 30 idle minutes, add --idle 1800 when creating the workspace. | W · same sleep PID after resume. idle_secs 1800 = 30 min; shortened pause test. |
| H38 | changed | Yes. We ran ARM64 images from Docker Hub and GHCR. To run containers inside a VM, we used a Docker-in-Docker image, started its Docker daemon and waited for it to be ready. | D · Docker Hub Alpine, GHCR uv, Docker hello-world after daemon ready. |
| H39 | verified-by-running | With thanks to Firecracker, libkrun and ignition. · Apache-2.0 | Both footers · git grep LICENSE, NOTICE and project README; attribution, not a runtime measurement. |
| Meta | changed | Both titles, descriptions, OG/Twitter text, “A fleet of VMs in your Mac mini”, 64-chip drawing and one-repo/four-attempt heading. | F · Mac mini is an illustration of a supported Apple silicon Mac; tests ran on MacBook Pro. G64, J and getting-started.md. Browser rendered both pages and card. |
| B01 | changed | v0.1.3 | I · same preview label as H01. |
| B02 | changed | From cold boot to 64 idle guests. Measurements from an Apple M1 Pro on 14 December 2026. · macOS 27.2.1 with Hypervisor.framework. Linux 6.18.67-flint, Alpine ext4, 512 MiB and 2 vCPUs per guest unless noted. · The harness starts each test group below a one-minute load average of 8 with no other flint VMMs running. These are VMM measurements, excluding CLI overhead. The median is p50; p90 and p99 describe the slower tail. Separate tests are marked below. This suite predates v0.1.3. | J · env, runs.*.at/load_start/other_vmms and benchmarks.md Testbed: M1 Pro, 8 cores, 16 GiB. Harness gate per group. |
| B-boot | verified-in-benchmark-data | Each dot represents one boot, from starting the VMM to the first guest agent reply over vsock. The 1-vCPU guest has the lower median, but also the slowest individual boot at 319.65 ms. · n = 50 per configuration / Chart JSON · cold-1cpu, cold-2cpu / Start load: 2.25 / 1.74 | J · cold-1cpu and cold-2cpu: samples_ms and stats, 50 each. |
| T-boot-1 | verified-in-benchmark-data | Percentiles in milliseconds · Series / p50 / p90 / p99 / Max<br>1 vCPU / 122.13 / 131.7 / 231.28 / 319.65<br>2 vCPU / 151.03 / 165.01 / 178.0 / 179.39 | J · cold-1cpu and cold-2cpu: samples_ms and stats, 50 each. |
| P0 | verified-in-benchmark-data | Time to first reply · ms · 1 vCPU 2 vCPU · series lengths 50, 50 · axis 100, 340, 60 | J · cold-1cpu and cold-2cpu: samples_ms and stats, 50 each. All plotted values, data table rows and corresponding Chart JSON series; indices in source order. |
| B-restore | changed | One warmed guest, one snapshot, 50 sequential restores. The median time to first reply was 18.85 ms. In separate runs after cache eviction, the first restore took about 0.2–1.2 seconds. · n = 50 · Chart JSON · restore / Start load: 2.90 · Why did restores get faster? · Restoring the interrupt controller erased a pending notification. The guest waited for an unrelated interrupt to notice the request. The VMM now reasserts pending interrupts before restarting the CPUs. | J · restore.samples_ms and stats; benchmarks.md IRQ fix and cold cache. Before 225 vs rounded 18.9 after. |
| T-restore-1 | verified-in-benchmark-data | Percentiles in milliseconds · Series / p50 / p90 / p99 / Max<br>2 vCPU / 18.85 / 19.93 / 22.14 / 23.69 | J · restore.samples_ms and stats; benchmarks.md IRQ fix and cold cache. Before 225 vs rounded 18.9 after. |
| T-restore-2 | verified-in-benchmark-data | Median reply time · ms · IRQ handling / p50 (ms)<br>Before / 225<br>After / 18.9 | J · restore.samples_ms and stats; benchmarks.md IRQ fix and cold cache. Before 225 vs rounded 18.9 after. |
| P1 | verified-in-benchmark-data | Warm restore to reply · ms ·  · series lengths 50 · axis 17, 25, 2 | J · restore.samples_ms and stats; benchmarks.md IRQ fix and cold cache. Before 225 vs rounded 18.9 after. All plotted values, data table rows and corresponding Chart JSON series; indices in source order. |
| P2 | verified-in-benchmark-data | Median reply time · ms · Rounded medians · sample size and load unavailable for the earlier run · series lengths 2 · axis Before, After | J · restore.samples_ms and stats; benchmarks.md IRQ fix and cold cache. Before 225 vs rounded 18.9 after. All plotted values, data table rows and corresponding Chart JSON series; indices in source order. |
| B-fork | changed | How long until every clone answers? Starting 32 restores together took 115.4 ms at the median. This measures the raw VMM, from first spawn to last reply, without the CLI. Separately, the CLI forked eight VMs in ~110–130 ms on a quiet M1 Pro. The CLI test did not report a sample count or exact load. · 3 runs per group · 0 failures / Chart JSON · fork / Start load: 2.44 | J · fork.results, wall_ms_all, footprint_mib; snapshots-and-forks.md separate CLI. |
| T-fork-1 | verified-in-benchmark-data | Median wall time · ms · Clones / Run 1 / Run 2 / Run 3 / Median<br>1 / 23.0 / 18.4 / 18.5 / 18.5<br>2 / 19.2 / 20.3 / 20.3 / 20.3<br>4 / 24.2 / 24.5 / 23.8 / 24.2<br>8 / 37.1 / 35.9 / 37.1 / 37.1<br>16 / 62.9 / 83.1 / 71.5 / 71.5<br>32 / 115.4 / 110.2 / 115.5 / 115.4 | J · fork.results, wall_ms_all, footprint_mib; snapshots-and-forks.md separate CLI. |
| T-fork-2 | verified-in-benchmark-data | Physical memory per clone · MiB · Clones / p50 MiB / Max MiB<br>1 / 6.1 / 6.1<br>2 / 6.1 / 6.2<br>4 / 6.1 / 6.5<br>8 / 6.35 / 6.6<br>16 / 6.5 / 6.6<br>32 / 6.5 / 6.7 | J · fork.results, wall_ms_all, footprint_mib; snapshots-and-forks.md separate CLI. |
| P3 | verified-in-benchmark-data | Median wall time · ms · Concurrent restores · series lengths 6 · axis 1, 2, 4, 8, 16, 32 | J · fork.results, wall_ms_all, footprint_mib; snapshots-and-forks.md separate CLI. All plotted values, data table rows and corresponding Chart JSON series; indices in source order. |
| P4 | verified-in-benchmark-data | Physical memory per clone · MiB · Median footprint by group size · series lengths 6 · axis 1, 2, 4, 8, 16, 32 | J · fork.results, wall_ms_all, footprint_mib; snapshots-and-forks.md separate CLI. All plotted values, data table rows and corresponding Chart JSON series; indices in source order. |
| B-density | verified-in-benchmark-data | Each clone has 512 MiB of guest RAM. Copy-on-write keeps untouched pages shared. The sum of physical footprints reached 395.5 MiB at the test cap. Memory pressure stayed normal. · One sequence · n = 64 / Chart JSON · density / Start load: 3.66 | J · density.points, running sum rounded to tenths, pressure and idle_cpu_pct including ps_axo. |
| T-density-1 | verified-in-benchmark-data | Cumulative physical memory · MiB · Clones / Added MiB / Total MiB<br>1 / 6.1 / 6.1<br>2 / 6.1 / 12.2<br>3 / 6.0 / 18.2<br>4 / 6.1 / 24.3<br>5 / 6.1 / 30.4<br>6 / 6.1 / 36.5<br>7 / 6.1 / 42.6<br>8 / 6.1 / 48.7<br>9 / 6.1 / 54.8<br>10 / 6.1 / 60.9<br>11 / 6.1 / 67.0<br>12 / 6.1 / 73.1<br>13 / 6.1 / 79.2<br>14 / 6.1 / 85.3<br>15 / 6.0 / 91.3<br>16 / 6.0 / 97.3<br>17 / 6.1 / 103.4<br>18 / 6.1 / 109.5<br>19 / 6.5 / 116.0<br>20 / 6.1 / 122.1<br>21 / 6.1 / 128.2<br>22 / 6.0 / 134.2<br>23 / 6.5 / 140.7<br>24 / 6.1 / 146.8<br>25 / 6.1 / 152.9<br>26 / 6.1 / 159.0<br>27 / 6.1 / 165.1<br>28 / 6.1 / 171.2<br>29 / 6.1 / 177.3<br>30 / 6.1 / 183.4<br>31 / 6.1 / 189.5<br>32 / 6.5 / 196.0<br>33 / 6.1 / 202.1<br>34 / 6.1 / 208.2<br>35 / 6.1 / 214.3<br>36 / 6.1 / 220.4<br>37 / 6.2 / 226.6<br>38 / 6.1 / 232.7<br>39 / 6.5 / 239.2<br>40 / 6.5 / 245.7<br>41 / 6.2 / 251.9<br>42 / 6.2 / 258.1<br>43 / 6.5 / 264.6<br>44 / 6.2 / 270.8<br>45 / 6.1 / 276.9<br>46 / 6.2 / 283.1<br>47 / 6.5 / 289.6<br>48 / 6.2 / 295.8<br>49 / 6.1 / 301.9<br>50 / 6.1 / 308.0<br>51 / 6.5 / 314.5<br>52 / 6.5 / 321.0<br>53 / 6.1 / 327.1<br>54 / 6.1 / 333.2<br>55 / 6.5 / 339.7<br>56 / 6.2 / 345.9<br>57 / 6.1 / 352.0<br>58 / 6.5 / 358.5<br>59 / 6.1 / 364.6<br>60 / 6.6 / 371.2<br>61 / 6.0 / 377.2<br>62 / 6.1 / 383.3<br>63 / 6.1 / 389.4<br>64 / 6.1 / 395.5 | J · density.points, running sum rounded to tenths, pressure and idle_cpu_pct including ps_axo. |
| T-density-2 | verified-in-benchmark-data | CPU usage · lifetime includes boot · Idle CPU per clone / n / Median / Mean / Max<br>2 s CPU delta / 16 / 0.25% / 0.4% / 1.4%<br>ps lifetime / 64 / — / 0.4% / 10.8% | J · density.points, running sum rounded to tenths, pressure and idle_cpu_pct including ps_axo. |
| P5 | verified-in-benchmark-data | Cumulative physical memory · MiB · Idle clones, added one at a time · series lengths 64 · axis 0, 400, 100 | J · density.points, running sum rounded to tenths, pressure and idle_cpu_pct including ps_axo. All plotted values, data table rows and corresponding Chart JSON series; indices in source order. |
| B-soak | verified-in-benchmark-data | 500 cold boots and 500 restores on two vCPUs, with zero failures. Each cycle ends after a ping and shutdown. One restore took 1,015.56 ms. Its cause is still open. The log scale keeps that outlier visible. · Warmup excluded: 289.8 ms / Chart JSON · soak / Start load: 3.58 | J · soak.warmup_ms, boot/restore samples_ms, failures and stats. |
| T-soak-1 | verified-in-benchmark-data | Percentiles in milliseconds · Series / p50 / p90 / p99 / Max<br>Boot / 150.11 / 162.89 / 179.28 / 196.8<br>Restore / 18.29 / 19.3 / 21.01 / 1015.56 | J · soak.warmup_ms, boot/restore samples_ms, failures and stats. |
| P6 | verified-in-benchmark-data | Reply time by cycle · ms, log scale · Boot Restore · series lengths 500, 500 · axis 10, 1200, 0 | J · soak.warmup_ms, boot/restore samples_ms, failures and stats. All plotted values, data table rows and corresponding Chart JSON series; indices in source order. |
| B-four | changed | The harness also restored a 4-vCPU snapshot 200 times in sequence, then ran four groups of 16. All 264 guests replied. Each parallel round was timed after all 16 processes had started. The highest per-clone idle CPU reading over two seconds was 3.4%. This was a VMM test; the CLI supports snapshots with up to two vCPUs. · 200 sequential + 64 parallel / Chart JSON · soak4 / Start load: 5.47 | J · soak4.sequential, rounds, concurrent_failures, idle_cpu_pct. bench.py timer after spawn; getting-started.md snapshot limit. |
| T-four-1 | verified-in-benchmark-data | Percentiles in milliseconds · Series / p50 / p90 / p99 / Max<br>Restore / 18.43 / 19.42 / 22.65 / 27.64 | J · soak4.sequential, rounds, concurrent_failures, idle_cpu_pct. bench.py timer after spawn; getting-started.md snapshot limit. |
| T-four-2 | verified-in-benchmark-data | Time to last reply · ms · Round / Clones / Wall ms / Failures<br>1 / 16 / 21.2 / 0<br>2 / 16 / 18.7 / 0<br>3 / 16 / 21.8 / 0<br>4 / 16 / 26.2 / 0 | J · soak4.sequential, rounds, concurrent_failures, idle_cpu_pct. bench.py timer after spawn; getting-started.md snapshot limit. |
| P7 | verified-in-benchmark-data | Sequential reply time by cycle · ms ·  · series lengths 200 · axis 16, 28, 3 | J · soak4.sequential, rounds, concurrent_failures, idle_cpu_pct. bench.py timer after spawn; getting-started.md snapshot limit. All plotted values, data table rows and corresponding Chart JSON series; indices in source order. |
| P8 | verified-in-benchmark-data | Time to last reply · ms · Round number · 16 concurrent restores each · series lengths 4 · axis 1, 2, 3, 4 | J · soak4.sequential, rounds, concurrent_failures, idle_cpu_pct. bench.py timer after spawn; getting-started.md snapshot limit. All plotted values, data table rows and corresponding Chart JSON series; indices in source order. |
| B-network | changed | The gated run downloaded 50 MiB at 555.6 MiB/s. A hundred small HTTP GETs took 70 ms, or 0.7 ms each. The separate policy tests compare an allowlist against full egress. Neither mode led consistently. · Chart JSON · net / Start load: 2.51 / Policy tests: three pairs of medians / M1 Pro · same OS and kernel · release build, sandbox on · 2 vCPU, 512 MiB · load not reported. | J · net.latency_n, latency_ms_total, latency_ms_per_request and throughput_mib_s; NETWORKING.md policy tests. |
| T-network-1 | verified-in-benchmark-data | Guest HTTP measurements · Gated test / Result<br>50 MiB download / 555.6 MiB/s<br>100 tiny GETs / 0.7 ms/request | J · net.latency_n, latency_ms_total, latency_ms_per_request and throughput_mib_s; NETWORKING.md policy tests. |
| T-network-2 | verified-in-benchmark-data | 50 MiB download · MiB/s · Run / Allow / Full<br>1 / 628 / 622<br>2 / 607 / 598<br>3 / 636 / 665 | J · net.latency_n, latency_ms_total, latency_ms_per_request and throughput_mib_s; NETWORKING.md policy tests. |
| T-network-3 | verified-in-benchmark-data | Tiny GET · ms per request · Run / Allow / Full<br>1 / 0.7 / 0.71<br>2 / 0.69 / 0.67<br>3 / 0.66 / 0.67 | J · net.latency_n, latency_ms_total, latency_ms_per_request and throughput_mib_s; NETWORKING.md policy tests. |
| P9 | verified-in-benchmark-data | 50 MiB download · MiB/s · Allow Full · medians by run · series lengths 3, 3 · axis 1, 2, 3 | J · net.latency_n, latency_ms_total, latency_ms_per_request and throughput_mib_s; NETWORKING.md policy tests. All plotted values, data table rows and corresponding Chart JSON series; indices in source order. |
| P10 | verified-in-benchmark-data | Tiny GET · ms per request · Allow Full · medians by run · series lengths 3, 3 · axis 1, 2, 3 | J · net.latency_n, latency_ms_total, latency_ms_per_request and throughput_mib_s; NETWORKING.md policy tests. All plotted values, data table rows and corresponding Chart JSON series; indices in source order. |
| B-files | changed | The shared directory used APFS through virtio-fs. Guest ext4 created small files faster; the shared directory had higher throughput in both sequential tests. · Separate M1 Pro tests · host timing for 2,000 files, guest timing for other rows · ¹ Host wall time, median of seven runs minus ~5 ms CLI overhead. Load ~4 with another build VM running. Ranges: 484–535 ms shared, 21–27 ms local. · Other rows: Alpine, 2 vCPU, 512 MiB, Linux 6.18.67-flint, load 3.5–5.4. Guest timings: 10,000 two-byte files; Git status averaged over 20 runs on 200 files; 64 MiB writes × 3 and direct reads × 5. | J · workspaces.md 2k host creates; virtio-fs.md Benchmarks for guest tests, original GiB/s. |
| T-files-1 | verified-in-benchmark-data | File operations and sequential I/O · Workload / Shared / Guest ext4<br>2k creates¹ / 532 ms / 27 ms<br>10k creates / 2.0–3.4 s / 80–100 ms<br>Git status / 7–8.5 ms / 0.5–1 ms<br>Write + fsync / 1–2 GiB/s / 0.32–0.42 GiB/s<br>Direct read / 5.3–5.8 GiB/s / 0.54–0.69 GiB/s | J · workspaces.md 2k host creates; virtio-fs.md Benchmarks for guest tests, original GiB/s. |
| B-extra | changed | These tests measure different operations. A workspace resume restores running processes, while exec sends a command into an already running guest. · Separate M1 Pro measurements. Exact loads and sample counts unavailable. · Exec round trip · 0.66 ms p50 · Median round trip over vsock to a running guest. · Warm resume · 26 ms example · The workspace guide reports a 26 ms start after a warm stop. That’s one example, not a median. | J · faq.md exec p50, workspaces.md warm stop/start transcript. W confirms process continuity, not a timing reproduction. |
| B03 | changed | Apple silicon · macOS 15+ · No sudo / v0.1.3 preview · Check the installed version before continuing. | I · same requirements as H04. |
| B04 | verified-by-running | `curl -fsSL https://flint.hatchway.run/install.sh \| sh` | I · Both installers verified SHA-256. Public script fetched with a local archive override; see release caveat. |
| R1 | removed | First workspace in 60 seconds | A · 2:47.30 on a clean install. |
| R2 | removed | Manual PATH setup always required | I · automatic in release installer. |
| R3 | removed | MCP agent executes a different approach in each fork | M · workspace_exec on fork returned 404. |
| R4 | removed | task-xxxx placeholders for diff and pull | F · use a real selected name and make a change first. |
| R5 | removed | Writable agent mount on a normal checkout | L · permission denied. |
| R6 | removed | Unqualified promise of secrets off disk | N · tested environment, not all possible guest writes. |
| R7 | removed | 0.33 ms exec lower bound | No qualifying source. |
| R8 | removed | 601.5 MB/s 1 GiB write | No qualifying source. |
| R9 | removed | ~20–50 ms typical warm start | W · observed 89 ms; retain only the documented example. |
- 0.1.3: secrets copy updated to the shipped fail-closed behaviour (capture refused unless the agent confirms the managed secret map and /run/secrets are empty; explicit --allow-secrets-in-snapshot override).
- Headline: "A fleet of VMs in your Mac mini." → "A fleet of VMs in your Mac." (user request; any Apple-silicon Mac).
- Hero lead: "Give each agent a fleet of computers. Create new ones. Fork a workspace into parallel attempts. Pull the winner back as a Git branch — your checkout never moves." (user copy; each clause maps to flint run/workspace create, workspace fork, workspace pull --branch, which fetches into the host repo without switching branches — docs/workspaces.md).
- Hero lead trimmed (user): removed "Pull the winner back as a Git branch — your checkout never moves."
- Mobile: installer command stays on one line (horizontal scroll + right-edge fade) instead of breaking mid-word; copy button copies the full command.
- Social title (og:title, twitter:title): "flintvm — A Fleet of VMs in your Mac" (user request).
- Demo snapshot renamed warm → store (user request; avoids confusion with warm restore / warm stop). Captions: flint snapshot app --name store; flint fork store -n N.
- Hero lead (user copy): "Run Firecracker-style microVMs on Apple silicon. Give each agent an entire fleet of computers. Create, fork and snapshot them. Build workspaces and run Docker images." 'Firecracker-style' not 'Firecracker-based': NOTICE says modeled on Firecracker, shares no Firecracker source. Docker images = OCI images pulled from registries incl. Docker Hub (README, docs/CLI.md pull).
- og.png regenerated with the flintvm wordmark and lid label; Docker FAQ postgres example adds -e POSTGRES_PASSWORD (the image exits without it; docs/CLI.md example).
- v0.3.0: version badge and FAQ download size (28,685,061 bytes ≈ 27 MiB, dist/v0.3.0) updated.
- v0.3.1 version labels.
- v0.3.2 version labels.
- v0.3.3 version labels.
- v0.3.4 version labels.
- v0.3.5 version labels.
- v0.3.6 version labels.
- v0.3.7 version labels.
- v0.3.8 version labels.
- v0.3.9 version labels.
- v0.3.10 version labels. MCP FAQ: plain-VM tools (CHANGELOG 0.3.10, docs/CLI.md mcp). New FAQ on the Hatchway plugin (docs/plugins.md: preview, consent plan, per-user LaunchAgents, no sudo; hatchway repo packaging/flintvm-plugin/README.md). Download 29,086,161 bytes ≈ 28 MiB.
