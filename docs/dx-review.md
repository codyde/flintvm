# First-run DX review (pre-1.0, lane/cli @ bcc0abb)

> **Status after RC1 (main @ 2e4c714).** This review is kept as the recorded
> first-run pass. Both P0s are fixed: per-VM disk clones are writable, and forks
> restore + reseed with a clean vsock transport (`tests/e2e-mac.sh` passes
> 12/12 against installed RC binaries). `flint run` now auto-pulls, the repo URL
> is correct, and `flint-vmm --help`/`--version` exist. Remaining items
> (cp-directory error copy, VMM/log error extraction, size display) are tracked;
> `cp` of a directory still reports `Broken pipe` in RC1. The RC install/doctor/e2e
> evidence is in the round-2 report; `docs/benchmarks.md` owns performance.

A hands-on pass over the install flow and every CLI command on the M1 Pro
testbed (macOS 27.2.1), with a fresh `HOME`, a release tarball built by
`scripts/release.sh`, and an image pulled from Docker Hub. The goal: find what a
new user hits in the first five minutes, in the order they hit it, and say
exactly what to change.

Ranked by user impact. "P0" means the advertised first command or a headline
feature fails.

The integration lane moved during this pass; everything below was re-tested on
`lane/cli` **bcc0abb** ("kernel: default from flint-image assets; doctor:
kernel/agent/OCI store/e2fsprogs checks; pull progress; ls ports"). The earlier
build's image-store and networking gaps are gone — `flint doctor` passes all 10
checks, `flint pull alpine` takes 1.7 s, and `-p 18081:80` really forwards.

## What is already good

Keep these; they are the reason the list below is short.

- **`flint doctor`.** Ten checks, all green on a fresh install, each failure
  with a `fix:` line, optional checks as `!`, `--json` for machines. This is the
  best part of the first-run experience.
- **OCI pull UX.** `resolve / download / verify / flatten / extract / metadata /
  done` with a real timing, then a concise success line. It tells you what it is
  doing without a wall of logs.
- **Errors with next steps.** `no VM matching "x"`, a duplicate name, `rm` on a
  running VM, a bad `--mem`, and `image "alpine" is not pulled yet` all print a
  concrete command. That is better than most tools at this stage.
- **Snapshot/fork output.** `✓ base snapshot clean saved in 508 ms · 2.50 GiB`
  and the fork table with per-clone boot times are the demo you want.
  `flint inspect` and `flint snapshots ls` are clear.
- **Install mechanics.** No sudo, sha256 enforced before anything is written,
  assets linked into place, hypervisor entitlement re-applied and verified, PATH
  hint tailored to the shell, and a version parsed from the tarball name.
- **`--net user` and port forwards.** The banner says `net user · -p 18081:80`,
  `inspect` shows the mapping, and a guest HTTP server is reachable at
  `127.0.0.1:18081`; outbound `wget http://example.com` works too.

## P0 — a fresh install cannot boot until a file mode is fixed

### 1. Per-VM disk clones inherit mode 0444 and the VMM cannot open them

The image store marks its base rootfs read-only (`-r--r--r--`, 0444) and
`flintd` clones it per VM with `clonefile(2)`, which preserves the mode. The VMM
then opens `disk.img` read-write and panics:

```
$ flint pull alpine && flint run alpine -- uname -a
error: flint-vmm exited before the guest was ready (exit 101)
  hint:
last VMM output:
thread 'main' panicked at crates/flint-vmm/src/bin/boot.rs:1397:51:
device setup failed: Custom { kind: Other, error: "open disk
/tmp/.../vms/<id>/disk.img: Permission denied (os error 13)" }
```

Evidence: `~/.flint/vms/<id>/disk.img` and the image rootfs are both
`-r--r--r--`; `chmod u+w` on the base rootfs makes the same `flint run` work
(boot 630 ms, `uname -a` prints aarch64 Linux). The user never sees a hint about
permissions; they see a VMM panic.

**Fix:** after `fsutil::clone_file(&image.rootfs, &disk)` in
`crates/flintd/src/manager.rs` (or inside `clone_file` for writable VM disks),
`chmod` the destination to 0644/0600. Add a regression test that pulls alpine,
boots it, and runs `uname -a`, with no `FLINT_*` environment. This is the single
blocker between the current tree and "install, pull, run".

### 2. `flint fork` fails after restore: "agent sync failed: agent closed the connection"

With a valid snapshot of a working VM:

```
$ flint fork s2 -n 2
error: agent sync failed: agent closed the connection
$ flint ls            # both clones state=error, console.log empty
```

The VMM side is healthy — its log shows `Restore-time = 14 ms`, `{"event":
"running","ms":24,"restored":true}` — then the daemon stops the clone when the
post-restore `configure`/`sync` to the agent fails. The agent's `serve_stream`
answers `ping` (the daemon gets a client) but the next request on a new
connection is closed. That points at the restored vsock muxer/backlog rather
than the agent logic. `flint logs <clone>` is empty, so the user has nothing to
act on.

**Fix:** keep the restored VM alive when the sync fails, log the agent error on
the console, and retry the post-restore handshake (new connection, longer
backoff). Check that the vsock device re-arms its listener after restore for a
*second* connection; this is also what the VMM's "vmid reseed push failed (guest
listener never answered)" warning was hinting at. Until it works, `fork` is not
releasable, because it is the headline feature.

## P1 — surprising behaviour and lost errors

### 3. `flint run` does not auto-pull, and the install text used to say it did

```
$ flint run alpine -- uname -a
error: image "alpine" is not pulled yet
  hint: run `flint pull alpine` first
```

The hint is good. But the whole pitch is `docker run` ergonomics, and Docker
auto-pulls. The installer's "Next" block has been changed to include `flint pull
alpine` in this lane, which papers over it. Either make `flint run` pull on a
missing image (with progress, unless `--quiet`) or keep the explicit pull and
make every doc/install path list it first. Do not rely on the error to teach the
flow.

### 4. `flint cp` on a directory regressed to "Broken pipe (os error 32)"

```
$ flint cp /tmp web:/tmp
error: Broken pipe (os error 32)
```

The previous build said `cannot read /tmp: Is a directory`; now the error is an
internal pipe failure. Validate the source stat before opening the stream and
return the product hint: "cp copies single files; tar the directory first". Same
for a guest destination that is a directory.

### 5. Boot-failure hints have an empty label and can show no cause

```
error: flint-vmm exited before the guest was ready (exit 0)
  hint:
last VMM output:
[... VMM lines ...]
--- guest console (stdout) ---
```

For the bad-init reproduction the console section was empty, so the actionable
`Kernel panic - not syncing: Requested init /nonexistent failed` never appeared.
The `hint:` label with nothing after it looks like a formatting bug. Pick the
last `panic`/`Requested init`/`error` line, put it on the first line, then a
short tail, then `flint logs NAME` for the rest.

### 6. The daemon silently ignores environment changes after it starts

```
$ flint daemon restart          # daemon now has the default init
$ FLINT_INIT=/nonexistent flint run --name x alpine -- true
✓ x ... booted in 442 ms        # the bogus init was ignored
```

`FLINT_INIT`, `FLINT_KERNEL`, `FLINT_AGENT` and `FLINT_ROOTFS` are read when
`flintd` starts and never again. That is defensible for a daemon, but the user
sees a success where they expected a failure (or vice versa), and nothing in
`flint doctor`/`flint info` shows the daemon's effective values. Pass per-VM
kernel/init/agent in the create request, or detect a diff and print "flintd was
started with different settings; run `flint daemon restart`".

### 7. The root help still links to the wrong repository

`flint --help` ends with `Docs: https://github.com/flint-vm/flint`. The project
is `codyde/flint`. One-line fix in `crates/flint/src/main.rs`; also check the
installer and README so every URL agrees.

## P2 — paper cuts worth fixing before the announcement

### 8. `flint help <cmd>` does not exist

```
$ flint help run
error: unrecognized subcommand 'help'
  tip: a similar subcommand exists: 'shell'
```

`disable_help_subcommand = true` makes the most natural discovery path fail.
Enable clap's `help` subcommand (or alias `flint h`). `flint run --help` works,
but users type `help` first.

### 9. `flint pull --help` still describes the old local store

`Pull an image (local dev store resolves instantly)` and the error for a broken
reference still mention the dev store. Pull is a real OCI pull now; say so.

### 10. `flint fork SOURCE -n 0` creates one VM

```
$ flint fork s2 -n 0 --no-start
NAME        STATE    BOOT
bold-llama  stopped     -
forked 1 VM from s2 in 1 ms
```

Zero is coerced to one. Reject it (`--count must be at least 1`) or honour it.
Scripts that compute a count will be wrong.

### 11. `flint-vmm --help` fails

```
$ ~/.flint/bin/flint-vmm --help
unknown flag: --help
[exit 2]
```

Add `--help`/`--version` (and ideally `--check` for "can this process create a
VM?") so the binary is diagnosable without the daemon. The installer test and
`flint doctor` both want it.

### 12. Global flags are repeated in all 22 subcommand helps

Every command lists `--json`, `--socket`, `--no-color`, `-q`. Show them once in
the root help and hide them from subcommands; keep `--help` focused on
command-specific flags.

### 13. `flint ls` shows `error` with no reason

After a failed boot the VM stays in `error` (good: the console is still there),
but the table gives no hint why. Two rows in this session looked identical
(disk permission, bad init). Add a `REASON`/`LAST ERROR` column for `--wide`, or
expose `last_error` in `inspect` so the next command is obvious.

### 14. `flint daemon --log <PATH>` has no description

Visible in `flint daemon --help` as `--log <PATH>` followed by blank. Add "write
the daemon log here (default ~/.flint/logs/flintd.log)".

### 15. Sizes are logical bytes, which alarms

`flint images` says a 9 MiB Alpine is `2.00 GiB`, and a 512 MiB VM snapshots to
`2.50 GiB` because the 2 GiB sparse root disk is counted. APFS clones make the
physical cost much smaller. Show both ("2.0 GiB logical, 180 MiB on disk") or
label the column `SIZE (LOGICAL)`; today it looks like flint wasted 2 GiB.

### 16. Doctor grammar when there are warnings

With no image pulled the summary was `2 checks needs attention (flint can run,
optional features may not)`. It should be "2 checks need attention". One
pluralisation helper.

## P3 — polish

- **Boot-time label.** The banner reports CLI round-trip time (442–630 ms in
  this session), while the docs and feed say ~115 ms to init. Label it `ready in
  480 ms (VMM 115 ms)` or say "from the CLI"; otherwise the tool appears to
  contradict its own headline.
- **Banner width.** `docker.io/library/alpine:latest · 2 vCPU · 512 MiB · net
  user · -p 18081:80` wraps in an 80-column terminal. Shorten the image
  reference to `alpine:latest` in the banner and keep the full reference in
  `inspect`.
- **Uninstall hint.** Three lines of absolute paths and brace expansion; make it
  one command or a compact block.
- **`flint ls --json`** includes absolute `kernel`, `rootfs`, `vm_dir` and
  `console_log` paths. Useful, but `~` shortening would match the human output
  and keep pasted JSON free of host paths.
- **Fork hostname.** A clone reports the snapshot's hostname in `uname -a`
  (`base2`), while `inspect` shows the new name. Set the hostname during restore
  (the agent has `configure`) or say it is inherited in `fork --help`.
- **Snapshot timing line** (`saved in 508 ms`) is dominated by the 2 GiB disk
  clone; label it or print the memory/disk split.

## Suggested order

1. Chmod the per-VM disk clone (P0 #1) — one line plus a test.
2. Fix the post-restore agent handshake so forks boot (P0 #2).
3. Auto-pull or make the pull explicit everywhere (P1 #3).
4. Error polish: cp directories, boot hint extraction, empty `hint:` (P1 #4/#5).
5. Daemon/env visibility (P1 #6), repo URL (P1 #7), `help` subcommand, count
   validation, VMM help, pull copy.
6. Size display and doctor grammar.

## Test-infrastructure note (not user-facing)

As of main @ 2e4c714, `cargo test --workspace` on macOS fails one unit test
that passes on Linux:
`crates/flint-image` `store::tests::flint_config_files_follow_image_config`.
Everything else (including the old flintd fake-backend and CLI e2e failures)
now passes. CI keeps the macOS test step advisory until this one is fixed, while
the build and the Linux pure-crate suite gate. The self-hosted `hvf` job runs
`tests/e2e-mac.sh` plus the agent e2e.

## How this was tested

- Release tarball built with
  `scripts/release.sh --version 0.1.1 --kernel ~/flint/assets/vmlinux` on the
  M1 Pro; installed with `install.sh` into a fresh `HOME` from the local tarball
  (`FLINT_INSTALL_FROM`) with the real sha256.
- `flint --help`, every subcommand `--help`, `flint doctor`, `info`, `ls`,
  `pull`, `images`, `run` (cold and warm), `exec`, `cp`, `logs`, `inspect`,
  `snapshot`, `snapshots`, `fork`, `daemon status/restart`.
- Networking: `flint run -d -p 18081:80`, guest `nc` responder, host
  `curl 127.0.0.1:18081` → body returned; guest `wget http://example.com` → 200.
- Negative paths: duplicate name, missing VM, bad memory string, `rm` running
  VM, directory `cp`, `fork -n 0`, bad `FLINT_INIT`, checksum mismatch, missing
  checksum, non-macOS install.
- VM: 2 vCPU / 512 MiB, `docker.io/library/alpine:latest` (2 GiB sparse disk),
  kernel 6.1.155 test Image, `flint-agent` as init. The release kernel is the
  pinned 6.18.67 build from `images/kernel`.
