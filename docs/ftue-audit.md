# First install → first workspace branch

2026-12-14 · Apple M1 Pro, macOS 27.2.1, Apple arm64. Baseline: published
December 14 preview, version `0.1.1` (not the lane build with the same version).
After: local release built with `scripts/release.sh --jobs 3 --kernel
~/flint/assets/vmlinux-flint` (same kernel SHA as preview). No publication.
Output below is excerpted; `<home>` replaces temporary paths. Times are
single observations, not a benchmark.

## Priorities

| Rank | Friction | Impact / effort | Decision |
|---|---|---|---|
| 1 | No Homebrew: pull fails after download | Blocker / medium | Bundle both ext4 tools and source. |
| 2 | Agent cannot unpack the repo; `.` may select the daemon's repo | Blocker / medium | Resolve paths and validate Git before building; extract as the image user. |
| 3 | Shell cannot find flint; installer lists competing commands | High / small | Announced, idempotent startup entry and one pasteable command. |
| 4 | Empty cache and idle daemon look broken; bare CLI dumps help | High / small | Informational rows, actionable next step and three examples. |
| 5 | Agent waits minutes, prints hundreds of package lines, advertises 12 GiB | High / small | One-time estimate and named steps on stderr; use the daemon's serialized build. |
| 6 | First workspace requires explicit pull, missing guest git says ENOENT | Medium / small | Auto-pull like run, identify guest Git, show how to enter the workspace. |
| 7 | Fork examples contain placeholders; no visible way to verify branch arrival | Medium / small | Named trial, edit, diff, pull and `git show` in getting started and regression test. |
| 8 | Cold agent build depends on several external package services | High / large | Prebuilt image proposal below; retain local build for now. |

## Reproduction and controls

```sh
u=$(mktemp -d /tmp/ftue.XXXXXX)
cd "$u"
env -i HOME="$u" PATH=/usr/bin:/bin:/usr/sbin:/sbin zsh
curl -fsSL https://flint-build.hatchway.run/install.sh | sh
```

Use a fresh home for each pass. Removing Homebrew from PATH **does not**
hide installed kegs: preview doctor still printed
`✓ e2fsprogs ... /opt/homebrew/opt/e2fsprogs/sbin/mke2fs`. To reproduce
the real missing-tools failure, I also ran the published binaries under
`sandbox-exec -p '(version 1)(allow default)(deny file-read* process-exec
(subpath "/opt/homebrew") (subpath "/usr/local"))'` with fresh state.
Stop that daemon before booting: an inherited outer sandbox prevents the
VMM from installing its own (`sandbox_init failed: Operation not permitted`).
For a complete boot I also wrapped **only** the two installed tools in that
profile and logged their invocation. No changes to system files.

### Install, PATH and doctor

```text
==> downloading flint-0.1.1-darwin-arm64.tar.gz
==> sha256 verified
flint 0.1.1 installed in ~/.flint
Add it to your PATH:
  echo 'export PATH="<home>/.flint/bin:$PATH"' >> <home>/.zshrc
  source <home>/.zshrc
Or use the full path for now: <home>/.flint/bin/flint doctor
Next:
  flint doctor                       # check this Mac
  flint run alpine -- uname -a       # first run pulls alpine, then boots (p50 151 ms, 2 vCPU)
zsh: command not found: flint
```

Preview with kegs denied:

```text
! images                  no images yet
    fix: flint pull alpine (or python:3.12-slim)
✗ e2fsprogs               mke2fs not found. Install e2fsprogs (`brew install e2fsprogs`) or set FLINT_MKE2FS
    fix: HOMEBREW_NO_AUTO_UPDATE=1 brew install e2fsprogs
! flintd                  not running on ~/.flint/flintd.sock
    fix: any flint command starts it, or run `flint daemon start`
1 check failed, 2 optional warning
$ flint pull alpine
flatten: layer 1/1
error: image error: mke2fs not found. Install e2fsprogs (`brew install e2fsprogs`) or set FLINT_MKE2FS
```

After, local `sh install.sh --from …` with kegs denied:

```text
==> Adding ~/.flint/bin to PATH in <home>/.zshrc for new terminals (--no-modify-path to skip)
Next (in this terminal):
  export PATH="$HOME/.flint/bin:$PATH" && flint doctor
· images                  empty cache · first run downloads the image
✓ e2fsprogs               mke2fs · ~/.flint/share/flint/mke2fs
· flintd                  idle · starts automatically when needed
all 10 checks passed
Next: flint run alpine -- uname -a
```

Two installs yielded one `# flint` block; `zsh -ic 'command -v flint'` and
sourcing `.bash_profile` resolved `<home>/.flint/bin/flint`. Both
`--no-modify-path` and `FLINT_NO_MODIFY_PATH=1` left `.zshrc` absent.
Inspected the single fish line `fish_add_path --path "$HOME/.flint/bin"`;
fish itself wasn't exercised. No symlinks into shared directories. Skip
automatic doctor and `doctor --fix`: there is no remaining setup step on a
healthy Mac, and neither can modify the calling shell's PATH.

### First boot

Before, bare `flint` started with `MicroVMs on Apple silicon, fast enough to
feel local`, `Usage: flint [OPTIONS] <COMMAND>` and the full command list.
With the keg accessible, `echo uname -a | flint run` printed
`image alpine is not local; pulling it`, `done: image ready in 1648 ms`,
`booted in 251 ms`, `total 1.93 s` (2.182 s wall). The advertised warm
boot figure wasn't the first-run time. On the lane, zero-total phases
show their descriptions rather than a misleading 0% bar.

```text
$ flint
Get started with flint

  flint doctor                       Check this Mac
  flint run                          Open a Linux shell (exit to leave)
  flint workspace create demo --image agent --repo .
                                     Copy the current Git repo into a workspace

For all commands: flint --help
$ echo 'uname -m' | flint run
First use: downloading alpine and preparing its Linux disk. Later runs use the local copy.
resolve: resolving alpine
download: 1 of 1 layers need download
verify: verified 9da433b04da5
flatten: layer 1/1
extract: 527 entries, 9.0 MiB content, 2.0 GiB disk
metadata: restored ownership/xattrs for 527 entries
done: image ready in 1711 ms
✓ fancy-osprey  alpine:latest · 2 vCPU · 512 MiB · net user  booted in 278 ms
aarch64
fancy-osprey removed in the background · total 2.03 s
```

Separate instrumented tool-only sandbox pass (before adding the `logical`
suffix to the pull size):

```text
$ flint pull alpine
done: image ready in 1793 ms
✓ docker.io/library/alpine:latest  pulled · 2.00 GiB · 1.82 s
$ cat tools.log
<home>/.flint/share/flint/mke2fs
<home>/.flint/share/flint/debugfs
$ flint run alpine -- uname -m
✓ nimble-swan  alpine:latest · 2 vCPU · 512 MiB · net user  booted in 242 ms
aarch64
nimble-swan removed in the background · total 252 ms
```

### Workspaces and first pull back to Git

Preview, without Alpine cached, `flint workspace create first` failed with
`error: image "alpine" is not pulled yet`. After a run it worked:
`✓ basic  docker.io/library/alpine:latest · 2 vCPU · 512 MiB · net full`.
Adding `--repo .` in a committed repo gave `error: guest agent: agent error
ENOENT: No such file or directory (os error 2)` (Alpine lacks Git).
Starting flintd outside the repo, then entering it and passing `--repo .`
gave `error: cannot use repo ".": fatal: not a git repository (or any of
the parent directories): .git`. Worse, it could select a different checkout.

Preview's automatic builder requested 2 GiB, over the shared testbed limit.
I ran the installed recipe explicitly at 1 GiB, then used the normal
`--image agent` path. This is a proxy for cold-build output, not a timing
of the published automatic create. Image store measured 3.2G with `du`.

```text
$ flint build -m 1g -f ~/.flint/share/flint/Flintfile -t agent >log 2>&1
$ wc -l log
     904 log
[15/15] CMD
[15/15] writing /etc/flint defaults
import registering agent
✓ agent  built · 12.00 GiB · 143524 ms
$ flint workspace create demo --image agent --repo .
error: guest tar failed: tar: /root/.flint-repo.tar: Cannot open: Permission denied
tar: Error is not recoverable: exiting now
$ flint workspace fork demo --clone-name trial
error: no workspace named "demo"
$ flint workspace diff trial
error: no VM matching "trial"
```

`flint run agent -- sh -c 'id; ls -ld /work /root'` confirmed UID 1001,
`/work` owned by agent and `/root` mode 0700. Create the private temporary
file as the guest user, stream into the existing inode, then `tar -xof`
to discard host ownership. No recursive chown, no world-readable repo.

Lane results (different fresh homes; the build was prewarmed in the second
pass and reused after an installer upgrade):

```text
$ flint workspace create first
First use: downloading alpine and preparing its Linux disk. Later runs use the local copy.
done: image ready in 1619 ms
✓ first  docker.io/library/alpine:latest · 2 vCPU · 512 MiB · net full
Open /work: flint workspace shell first
$ flint workspace create invalid --image agent --repo .
error: fatal: not a git repository (or any of the parent directories): .git
  hint: use --repo with a Git checkout that has at least one commit, or omit --repo
$ cd repo
$ flint workspace create bare --repo .
error: cannot run git in the guest (agent error ENOENT: No such file or directory (os error 2)); try --image agent

$ time flint pull agent
One-time agent build: about 2–3 minutes and ~3 GB on disk. Later workspaces reuse it.
Preparing the Ubuntu base image…
[4/15 · 5s] Installing Git, compilers, Python and Go
[5/15 · 80s] Installing Node.js
[6/15 · 92s] Installing uv
[7/15 · 94s] Installing the Docker CLI
[8/15 · 98s] Installing pnpm, Claude Code, Codex and opencode
[9/15 · 124s] Creating the agent user and /work
Saving the agent image…
✓ agent  ready · 12.00 GiB · 2m44s
$ time flint pull agent
✓ agent  ready · 12.00 GiB · 0 ms
flint pull agent  0.00s user 0.00s system 63% cpu 0.005 total
$ time flint workspace create demo --image agent --repo .
✓ demo  agent · 2 vCPU · 512 MiB · net full · repo <home>/repo
Open /work: flint workspace shell demo
flint workspace create demo --image agent --repo .  0.01s user 0.00s system 1% cpu 0.630 total
$ flint workspace exec demo -- id
uid=1001(agent) gid=1001(agent) groups=1001(agent)
$ flint workspace fork demo --clone-name trial
NAME   STATE    BOOT
trial  running  139 ms
forked 1 VM from workspace demo in 178 ms · secrets cleared
$ flint workspace exec trial -- sh -c 'cd /work && echo second >> sample'
$ flint workspace diff trial
@@ -1 +1,2 @@
 base
+second
$ flint workspace pull trial --branch result
✓ pulled trial → branch result (d75b17af0d57) in <home>/repo
$ git show result:sample
base
second
$ flint rm -f trial
✓ trial  removed
$ flint workspace rm demo
✓ demo  removed
```

The test asserts the host copy still says `base`. Fork cleanup was itself
confusing: `workspace rm trial` returned `error: no workspace named "trial"`
and the parent refused removal with `workspace demo has 1 fork (trial)`.
Use `flint rm -f trial` first. `run` and `exec` consume redirected stdin;
use `</dev/null` if scripting via a shell heredoc or the rest of the script
can disappear into the guest. The new release smoke test uses a script file.

Residual UX: package steps can be quiet for over a minute. Elapsed times
are emitted on step boundaries, not continuous download estimates. Step
numbers refer to the full Flintfile, including non-RUN metadata. For full
package logs, build the recipe explicitly with `flint build -m 1g -f
~/.flint/share/flint/Flintfile -t agent-debug`. Local repo mode requires
a working host Git and at least one commit; `--repo` is optional. The M1
had Command Line Tools installed; no separate vanilla macOS image tested.

## Verification and release handoff

Final release rebuild (25,900 KiB): **32 passed, 0 failed** and the full
fresh-home smoke test exited 0. `flint run` reported 2.00 s total cold,
221 ms warm. Selected output:

```text
flint workspace create demo --image agent --repo .  0.03s user 0.02s system 0% cpu 2:25.00 total
uid=1001(agent) gid=1001(agent) groups=1001(agent)
forked 1 VM from workspace demo in 174 ms · secrets cleared
✓ pulled trial → branch result (8f42d4ca622f) in <home>/repo
✓ trial  removed
✓ demo  removed
✓ agent  ready · 12.00 GiB logical · 0 ms
flint pull agent  0.00s user 0.00s system 70% cpu 0.005 total
PASS: agent fork → diff → branch
✓ flintd stopped
```

* A separate fully cold `flint workspace create demo --image agent --repo .`
  took `2:34.48 total`, including image creation and checkout. `trial`
  forked in 191 ms. Pull returned `✓ pulled trial → branch result
  (2aa536b1338f)` and `git show result:sample` printed `base` then `second`.
  That pass caught the incorrect cleanup command above. The corrected
  cached path printed `✓ trial  removed`, `✓ demo  removed` and
  `PASS: agent fork → diff → branch`.
* Built the local release with the pinned arm64 kernel, ad hoc entitlement
  verification and tarball checksum. Archive ~25 MiB. Ran
  `tests/e2e-mac.sh` with `FLINT_BIN`, `FLINTD_BIN`, `FLINT_VMM`,
  `FLINT_KERNEL` and `FLINT_AGENT` set to the staged release: `32 passed,
  0 failed`, including root-user Alpine repo import and fork/pull.
  `tests/ftue-mac.sh` adds the installer and non-root agent path:

  ```sh
  timeout 600 bash tests/ftue-mac.sh dist/flint-<version>-darwin-arm64.tar.gz
  ```

* Rebuilt from an installed copy, `JOBS=1 bash
  ~/.flint/share/flint/build-e2fsprogs.sh ../rebuilt` under system-only PATH:
  `e2fsprogs-1.47.3.tar.xz: OK`, `mke2fs 1.47.3 (8-Jul-2025)`,
  `debugfs 1.47.3 (8-Jul-2025)` and only libSystem on both.
  ShellCheck and rustfmt passed for changed installer/build/FTUE scripts
  and Rust files. Dry-ran `scripts/set-version.sh` on release files in a
  disposable Git repo and verified the source pin was unchanged.
* Coordinate the installer and tarball rollout. The previous installer
  copies unknown files as 0644, disabling the new tools. Deploy the new
  installer before changing `latest`. For upgrades stop the existing
  daemon so the new daemon binary is used. No remote changes were made.

## Distribution decisions

* **Standalone programs:** kernel.org e2fsprogs 1.47.3, pinned SHA-256;
  Apple arm64, target macOS 15. `otool -L` on both showed only
  `/usr/lib/libSystem.B.dylib`. Static private libraries, not a static Apple
  system runtime. Retains staging, UID/xattr replay and case collision
  fallback. A builder VM would add a second boot path, initramfs and disk
  transport; a Rust writer must independently validate ext4 features,
  metadata, hard links and recovery. Neither fits a low-risk first release.
* **GPL-2:** ship the unmodified 7 MiB source archive, license/exception
  text, config and exact rebuild script **inside** the tarball beside the
  executables, including in the formula. Keep these together. The tools
  are invoked as separate processes. flint stays Apache-2.0. Continue
  shipping the separate matching Linux source bundle per `images/kernel`.
  Build host needs network for verified upstream source, or place the
  pinned archive alongside the script. No runtime fetch of tools.
* **Agent prebuild proposal:** serve a signed manifest keyed by arm64,
  recipe digest, agent digest and image schema. Include OCI defaults,
  logical size, allocated extent map and SHA-256 of each compressed chunk
  and reconstructed disk. Use resumable 16 MiB zstd chunks of nonzero
  extents; create a sparse 12 GiB temporary disk, validate offsets, bounds,
  digests and signature before atomic registration. Plan for ~1–2 GB
  compressed (estimate, not measured); 1.5 GB takes ~120 s at 100 Mb/s,
  so prefer local builds on slow links. Reuse local registered images
  first. Gate publication on redistribution rights for vendor CLIs,
  Ubuntu source obligations, build provenance, secret scrubbing and update
  policy. Today `flint pull agent` prewarms locally; no remote image shipped.
