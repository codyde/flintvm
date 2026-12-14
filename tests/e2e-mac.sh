#!/bin/bash
# Real-HVF end-to-end test for flint on an Apple silicon Mac.
#
#   tests/e2e-mac.sh
#
# Runs entirely in an isolated FLINT_DATA_DIR / FLINT_SOCKET / image store and
# cleans up every VMM it started, even on failure. Prints a PASS/FAIL table.
# Requires a signed flint-vmm and a guest kernel; see README/doctor.
set -uo pipefail

ROOT=$(cd "$(dirname "$0")/.." && pwd)
FLINT=${FLINT_BIN:-$ROOT/target/release/flint}
FLINTD=${FLINTD_BIN:-$ROOT/target/release/flintd}
TMP=$(mktemp -d "${TMPDIR:-/tmp}/flint-e2e.XXXXXX")

export FLINT_DATA_DIR="$TMP/data"
export FLINT_SOCKET="$TMP/data/flintd.sock"
export FLINT_IMAGE_STORE="$TMP/images"
export FLINTD

die() { echo "e2e: $*" >&2; exit 2; }

[ -x "$FLINT" ] || die "$FLINT not found (cargo build --release -p flint -p flintd -p flint-vmm-bin)"
[ -x "$FLINTD" ] || die "$FLINTD not found"
[ "$(uname -s)" = Darwin ] || die "this test needs macOS"
[ "$(uname -m)" = arm64 ] || die "this test needs Apple silicon"

if [ -z "${FLINT_KERNEL:-}" ]; then
  for candidate in \
    "$(ls -1 "$HOME"/.flint/kernels/flint-kernel-*-arm64 2>/dev/null | tail -1)" \
    "$HOME/flint/assets/vmlinux-flint" \
    "$HOME/.flint/assets/vmlinux" \
    "$HOME/flint/assets/vmlinux"; do
    if [ -n "$candidate" ] && [ -f "$candidate" ]; then FLINT_KERNEL=$candidate; break; fi
  done
fi
[ -n "${FLINT_KERNEL:-}" ] && [ -f "$FLINT_KERNEL" ] || die "no guest kernel; set FLINT_KERNEL"
export FLINT_KERNEL

if [ -z "${FLINT_AGENT:-}" ]; then
  for candidate in "$ROOT/dist/flint-agent-aarch64" "$HOME/.flint/assets/flint-agent"; do
    if [ -f "$candidate" ]; then FLINT_AGENT=$candidate; break; fi
  done
fi
[ -n "${FLINT_AGENT:-}" ] && [ -f "$FLINT_AGENT" ] || die "no flint-agent; run crates/flint-agent/scripts/build-agent.sh"
export FLINT_AGENT

cleanup() {
  "$FLINT" daemon stop >/dev/null 2>&1
  # Kill anything still holding a VM store under our temp data dir.
  for pid in $(pgrep -f "flint-vmm .*--store $TMP/data/vms" 2>/dev/null); do
    kill -TERM "$pid" 2>/dev/null
  done
  sleep 0.3
  for pid in $(pgrep -f "flint-vmm .*--store $TMP/data/vms" 2>/dev/null); do
    kill -KILL "$pid" 2>/dev/null
  done
  rm -rf "$TMP"
}
trap cleanup EXIT INT TERM

NOW_MS() { python3 -c 'import time;print(int(time.time()*1000))'; }
PASS=0
FAIL=0
LINE_MS=0
declare -a TABLE

pass() {
  local name=$1 elapsed=$(( $(NOW_MS) - LINE_MS ))
  PASS=$((PASS + 1))
  TABLE+=("PASS|$name|${elapsed} ms")
  printf '  ✓ %s (%s ms)\n' "$name" "$elapsed"
}
fail() {
  local name=$1 detail=${2:-} elapsed=$(( $(NOW_MS) - LINE_MS ))
  FAIL=$((FAIL + 1))
  TABLE+=("FAIL|$name|${elapsed} ms")
  printf '  ✗ %s (%s ms)%s\n' "$name" "$elapsed" "${detail:+ — $detail}"
}
begin() { LINE_MS=$(NOW_MS); printf '→ %s\n' "$1"; }

echo "flint e2e: data=$FLINT_DATA_DIR"
echo "kernel: $FLINT_KERNEL"
echo "agent:  $FLINT_AGENT"

# 1. pull ------------------------------------------------------------------
begin "pull alpine"
if out=$("$FLINT" pull alpine 2>&1); then pass "pull alpine"; else fail "pull alpine" "$(echo "$out" | tail -1)"; fi

# 2. run uname -------------------------------------------------------------
begin "run alpine -- uname -a"
out=$("$FLINT" run alpine -- uname -a 2>&1)
if [ $? -eq 0 ] && echo "$out" | grep -q aarch64; then
  pass "run uname (exit 0, aarch64)"
else
  fail "run uname" "$(echo "$out" | tail -2 | tr '\n' ' ')"
fi

# 3. boot a labelled VM and exec exit code ---------------------------------
begin "run -d labelled VM"
if out=$("$FLINT" run -d --name e2e --label suite=e2e --label team=dx alpine 2>&1); then
  pass "run -d --label"
else
  fail "run -d --label" "$(echo "$out" | tail -1)"
fi

begin "exec exit code"
"$FLINT" exec e2e -- sh -c 'exit 7' >/dev/null 2>&1
code=$?
if [ "$code" -eq 7 ]; then pass "exec propagates exit 7"; else fail "exec exit code" "got $code, want 7"; fi

# 4. cp both ways ----------------------------------------------------------
begin "cp up/down"
printf 'hello e2e\n' > "$TMP/file.txt"
if "$FLINT" cp "$TMP/file.txt" e2e:/tmp/e2e.txt >/dev/null 2>&1 &&
   [ "$("$FLINT" exec e2e -- cat /tmp/e2e.txt 2>/dev/null)" = "hello e2e" ] &&
   "$FLINT" cp e2e:/tmp/e2e.txt "$TMP/back.txt" >/dev/null 2>&1 &&
   cmp -s "$TMP/file.txt" "$TMP/back.txt"; then
  pass "cp file up and down"
else
  fail "cp file up and down"
fi

# 4b. directory copy both ways (tar over raw stdin; >2 MiB exercises streaming)
begin "cp directory up/down"
rm -rf "$TMP/tree" "$TMP/tree-back"
mkdir -p "$TMP/tree/sub"
printf 'tree file\n' > "$TMP/tree/a.txt"
printf 'nested\n' > "$TMP/tree/sub/b.txt"
dd if=/dev/zero of="$TMP/tree/sub/blob.bin" bs=1m count=3 2>/dev/null
if "$FLINT" cp "$TMP/tree" e2e:/tmp/tree >/dev/null 2>&1 &&
   [ "$("$FLINT" exec e2e -- sh -c 'wc -c < /tmp/tree/sub/blob.bin' 2>/dev/null | tr -d ' ')" = "3145728" ] &&
   "$FLINT" cp e2e:/tmp/tree "$TMP/tree-back" >/dev/null 2>&1 &&
   cmp -s "$TMP/tree/a.txt" "$TMP/tree-back/a.txt" &&
   cmp -s "$TMP/tree/sub/b.txt" "$TMP/tree-back/sub/b.txt" &&
   cmp -s "$TMP/tree/sub/blob.bin" "$TMP/tree-back/sub/blob.bin"; then
  pass "cp directory up and down (3 MiB blob)"
else
  fail "cp directory up and down"
fi

# 5. snapshot + fork 4 -----------------------------------------------------
begin "snapshot + fork"
if "$FLINT" snapshot e2e --name warm --label stage=warm >/dev/null 2>&1 &&
   out=$("$FLINT" fork warm -n 4 --name-prefix e2e- --json 2>&1) &&
   [ "$(echo "$out" | python3 -c 'import json,sys; print(len(json.load(sys.stdin)))')" = "4" ]; then
  pass "fork 4 from snapshot"
else
  fail "fork 4 from snapshot" "$(echo "${out:-snapshot}" | tail -1)"
fi

begin "clones running"
running=$("$FLINT" ls --json 2>/dev/null | python3 -c 'import json,sys; print(len([v for v in json.load(sys.stdin) if v["state"]=="running"]))')
if [ "$running" = "5" ]; then pass "5 running (parent + 4 clones)"; else fail "clones running" "got $running"; fi

# 6. labels filter ---------------------------------------------------------
begin "labels filter"
count=$("$FLINT" ls --json --filter label=suite=e2e 2>/dev/null | python3 -c 'import json,sys; print(len(json.load(sys.stdin)))')
if [ "$count" = "5" ]; then pass "label filter (5 VMs)"; else fail "label filter" "got $count, want 5"; fi

# 7. a fork got its own hostname from the combined restore sync ------------
begin "fork hostname"
clone=$("$FLINT" ls --json 2>/dev/null | python3 -c 'import json,sys; print(next(v["name"] for v in json.load(sys.stdin) if v["name"].startswith("e2e-")))')
got=$("$FLINT" exec "$clone" -- hostname 2>/dev/null)
if [ "$got" = "$clone" ]; then pass "fork hostname ($clone)"; else fail "fork hostname" "got '$got', want '$clone'"; fi

# 8. raw connect to the agent (5252) and ping ------------------------------
begin "connect 5252 + ping"
if python3 - "$FLINT" <<'PY'
import json, os, select, struct, subprocess, sys, time
flint = sys.argv[1]
p = subprocess.Popen([flint, "connect", "e2e", "5252"], stdin=subprocess.PIPE,
                     stdout=subprocess.PIPE, stderr=subprocess.PIPE)
frame = json.dumps({"op": "ping"}).encode()

def read_exact(n, deadline):
    buf = b""
    while len(buf) < n:
        remaining = deadline - time.time()
        if remaining <= 0:
            sys.exit("timeout reading the agent frame")
        r, _, _ = select.select([p.stdout], [], [], remaining)
        if not r:
            sys.exit("timeout reading the agent frame")
        chunk = os.read(p.stdout.fileno(), n - len(buf))
        if not chunk:
            err = p.stderr.read().decode(errors="replace").strip()
            sys.exit(f"connection closed before a frame: {err}")
        buf += chunk
    return buf

deadline = time.time() + 8
p.stdin.write(struct.pack(">I", len(frame)) + frame)
p.stdin.flush()
n = struct.unpack(">I", read_exact(4, deadline))[0]
event = json.loads(read_exact(n, deadline))
p.kill()
if event.get("kind") != "pong":
    sys.exit(f"unexpected frame: {event}")
PY
then pass "raw vsock connect + agent ping"; else fail "raw vsock connect + ping"; fi

# 9. snapshot list/inspect, prune no-op -----------------------------------
begin "snapshot metadata"
if "$FLINT" snapshots ls --json 2>/dev/null | python3 -c '
import json,sys
snaps=json.load(sys.stdin)
s=[x for x in snaps if x["name"]=="warm"][0]
assert s["labels"]["stage"]=="warm", s["labels"]
' && "$FLINT" snapshots inspect warm >/dev/null 2>&1; then
  pass "snapshot labels + inspect"
else
  fail "snapshot labels + inspect"
fi

# 10. import a prebuilt disk (round-trip through the store) ----------------
begin "images import"
MKE2FS=$(command -v mke2fs 2>/dev/null || true)
[ -n "$MKE2FS" ] || MKE2FS=$(ls /opt/homebrew/opt/e2fsprogs/sbin/mke2fs 2>/dev/null || true)
truncate -s 16m "$TMP/import.ext4"
"$MKE2FS" -q -t ext4 -F "$TMP/import.ext4" >/dev/null 2>&1
if [ -x "$MKE2FS" ] && "$FLINT" images import e2e-import "$TMP/import.ext4" --label origin=e2e >/dev/null 2>&1 &&
   "$FLINT" images --json | python3 -c '
import json,sys
imgs=json.load(sys.stdin)
assert any(i["reference"]=="e2e-import" and i["kind"]=="imported" for i in imgs), imgs
'; then
  pass "images import (ext4 validated)"
else
  fail "images import"
fi

# 10b. import a bootable disk, boot it, and reach the network ----------------
begin "imported disk + network"
rootfs=$("$FLINT" images --json 2>/dev/null | python3 -c '
import json,sys
print(next(i["rootfs"] for i in json.load(sys.stdin) if i["reference"].endswith("alpine:latest")))
')
if "$FLINT" images import e2e-bootable "$rootfs" >/dev/null 2>&1 &&
   "$FLINT" run -d --name e2e-net e2e-bootable >/dev/null 2>&1 &&
   "$FLINT" exec e2e-net -- sh -c 'wget -qO- -T 8 http://example.com' 2>/dev/null | grep -qi "Example Domain"; then
  pass "imported disk boots and reaches example.com"
else
  fail "imported disk + network"
fi

# 10c. disk persistence across stop + import --------------------------------
# Regression for the 1 MiB descriptor cap: large writes (4 MiB virtio-blk bios)
# were rejected with IOERR, so data files became holes and disks imported from
# a stopped VM were corrupt (python3 SIGSEGV, torn apt lists).
begin "disk persistence stop + import"
if "$FLINT" exec e2e -- sh -c 'mkdir -p /root/diag && for i in 1 2 3 4; do dd if=/dev/urandom of=/root/diag/f$i bs=1M count=16 status=none || exit 1; done && cd /root/diag && sha256sum f1 f2 f3 f4 > SUMS && sync' >/dev/null 2>&1; then
  "$FLINT" stop e2e >/dev/null 2>&1
  disk=$("$FLINT" ls --json 2>/dev/null | python3 -c 'import json,sys; print([v["rootfs"] for v in json.load(sys.stdin) if v["name"]=="e2e"][0])' 2>/dev/null)
  if [ -n "$disk" ] && "$FLINT" images import e2e-persist "$disk" >/dev/null 2>&1 &&
     "$FLINT" run -d --name e2e-persist-run e2e-persist >/dev/null 2>&1; then
    sleep 0.6
    if "$FLINT" exec e2e-persist-run -- sh -c 'cd /root/diag && sha256sum -c SUMS' >/dev/null 2>&1; then
      pass "data survives stop + import (4x16 MiB files verified)"
    else
      fail "data survives stop + import" "sha256sum -c failed in imported VM"
    fi
    "$FLINT" rm -f e2e-persist-run >/dev/null 2>&1
  else
    fail "data survives stop + import" "import or boot failed"
  fi
else
  fail "data survives stop + import" "could not write test data in guest"
fi

# 11. clean up -------------------------------------------------------------
begin "rm all"
names=$("$FLINT" ls --json 2>/dev/null | python3 -c 'import json,sys; print(" ".join(v["name"] for v in json.load(sys.stdin)))')
if "$FLINT" rm -f $names >/dev/null 2>&1 &&
   [ "$("$FLINT" ls --json 2>/dev/null | python3 -c 'import json,sys; print(len(json.load(sys.stdin)))')" = "0" ]; then
  pass "rm all VMs"
else
  fail "rm all VMs"
fi

"$FLINT" daemon stop >/dev/null 2>&1

echo
echo "──────────────────────────────────────────────"
printf '%-6s %-38s %s\n' "RESULT" "STEP" "TIME"
for row in "${TABLE[@]}"; do
  IFS='|' read -r status name ms <<< "$row"
  printf '%-6s %-38s %s\n' "$status" "$name" "$ms"
done
echo "──────────────────────────────────────────────"
echo "$PASS passed, $FAIL failed"
[ "$FAIL" -eq 0 ]
