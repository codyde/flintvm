# 60-second flint demo

A recordable script that shows what flint is for: real VMs that boot in a blink,
fork in parallel, keep working when idle, and can run Docker inside.

Record on an M1/M2/M3 Mac with the RC installed (`install.sh`), the `alpine` and
`docker:27-dind` images already pulled, and a quiet machine. Terminal font 14–16
pt, 100×32 or larger. Times are narration beats, not hard cuts.

## Setup (before recording)

```sh
flint pull alpine
flint pull docker:27-dind       # ~11 s; don't record this
flint doctor                    # all green
```

Pre-pulling keeps the first-run pull out of the 60 seconds; if you want to show
it, add 2 s after the first `run` and mention "first run pulls the image".

## The script

| Beat | Say / do |
|---|---|
| **0:00** | "flint runs real Linux VMs on Apple silicon — no shared Docker VM. Watch." |
| **0:04** | `flint run alpine -- uname -a` — "It boots a kernel, runs the command, and cleans up. `aarch64`, a real guest." |
| **0:12** | `flint run -d --name app alpine` then `flint exec app -- sh -c 'echo hi from $(uname -m); cat /etc/alpine-release'` — "`exec` streams output and propagates exit codes, like `docker exec`." |
| **0:19** | `flint shell app` — type `uname -a`, then `exit` (or Ctrl-] to detach). "A real PTY, resized to your window." |
| **0:24** | `flint snapshot app --name clean` — "A snapshot of CPU, GIC, RAM and disk: tens of milliseconds." |
| **0:27** | `flint fork clean -n 8` — "Eight clones, restored in parallel. Copy-on-write memory, their own disks, MACs and clock." |
| **0:33** | `flint ls` — "Eight running VMs; they're idle at ~0.007% CPU each." |
| **0:36** | `printf '\x00\x00\x00\x0d{"op":"ping"}' \| flint connect app 5252 \| xxd` — "`connect` is raw guest vsock, Firecracker's protocol. The guest agent answers pong." |
| **0:40** | `flint run -d --name docker -m 1g docker:27-dind` then `flint exec docker -- sh -c 'dockerd >/tmp/dockerd.log 2>&1 &'` — "A VM with Docker inside it — plain `dockerd`, the pinned kernel has cgroups and nftables." |
| **0:47** | `flint exec docker -- docker run --rm hello-world` — "Containers inside a VM that is itself disposable." |
| **0:55** | `flint rm -f $(flint ls --json \| python3 -c 'import json,sys; print(" ".join(v["name"] for v in json.load(sys.stdin)))')` — "Everything cleaned up. No sudo, no daemon on your Mac." |
| **0:59** | "flint. MicroVMs that feel local." |

## Exact command block (copy/paste for the recording)

```sh
flint run alpine -- uname -a

flint run -d --name app alpine
flint exec app -- sh -c 'echo hi from $(uname -m); cat /etc/alpine-release'
flint shell app
# inside: uname -a ; exit   (or Ctrl-] to detach)

flint snapshot app --name clean
flint fork clean -n 8
flint ls

printf '\x00\x00\x00\x0d{"op":"ping"}' | flint connect app 5252 | xxd

flint run -d --name docker -m 1g docker:27-dind
flint exec docker -- sh -c 'dockerd >/tmp/dockerd.log 2>&1 &'
flint exec docker -- docker run --rm hello-world

# clean up
flint rm -f $(flint ls --json | python3 -c 'import json,sys; print(" ".join(v["name"] for v in json.load(sys.stdin)))')
```

## What the viewer should see (trimmed, real output)

```console
$ flint run alpine -- uname -a
✓ brave-ibex  alpine:latest · 2 vCPU · 512 MiB · net user  booted in 158 ms
Linux brave-ibex 6.18.67-flint #1 SMP 2024-01-01 00:00:00 UTC aarch64 Linux
brave-ibex removed in the background · total 1.76 s

$ flint snapshot app --name clean
✓ app  snapshot clean saved in 140 ms · 2.50 GiB logical

$ flint fork clean -n 8
NAME          STATE    BOOT
hidden-tapir  running  568 ms
wild-falcon   running  569 ms
spry-orca     running  574 ms
fancy-finch   running  577 ms
silent-wren   running  573 ms
witty-lynx    running  574 ms
rosy-whale    running   85 ms
solar-marlin  running  569 ms
forked 8 VMs from clean in 604 ms
```

Fork times vary with host load (the official quiet-window run shows ~110–130 ms
for 8 VMs); the first run above included the 1567 ms image pull.
`flint ls --json` is the machine-readable form used above.

## Optional beats (if you have time)

- `flint run -p 8080:80 nginx`, then `curl http://127.0.0.1:8080/` from the Mac —
  userspace port forwarding, no sudo, no LAN exposure.
- `flint ls --filter label=stage=clean` after labeling the snapshot and forks.
- `flint snapshots ls` / `flint snapshots inspect app/clean` — snapshot metadata.
- `flint images` — the OCI store; `flint images import` for a prebuilt ext4.

## Do not say

- "Instant" without the number; say "cold boot p50 122 ms (1 vCPU) / 151 ms
  (2 vCPU), restore → reply 18.9 ms p50, ~200 ms from the CLI, fork 8 in
  ~110–130 ms".
- "Secure isolation" — 0.1 is for trusted workloads.
- "Docker replacement" — it is a machine where Docker runs, not a container
  manager.
- "Unlimited vCPUs" — snapshots/forks/warm stop support at most 4 vCPU VMs; the CLI enforces it.
