#!/bin/bash
# Host directory sharing (virtio-fs) end-to-end test on an Apple silicon Mac.
#
# Exercises `flintvm run -v HOST:GUEST[:ro]`, guest/host live mutations, git in
# the guest on a shared repo, snapshot/fork semantics, and optionally the
# benchmark (`--bench`). Uses an isolated FLINTVM_DATA_DIR / socket / image store
# and cleans up every VM it starts.
#
# Required env (defaults in parentheses):
#   FLINTVM_BIN, FLINTD_BIN, FLINTVM_VMM_BIN   release binaries in target/release
#   FLINTVM_KERNEL                            (~/flint/assets/vmlinux-flint)
#   FLINTVM_AGENT                             (dist/flint-agent-aarch64)
#   FLINTVM_VIRTIOFS_IMAGE                    optional ext4 with a current /sbin/flint-agent + git
#                                           (default: build alpine+git with `flintvm build`)
#                                           (default /tmp/fs-git.ext4)
set -uo pipefail

ROOT=$(cd "$(dirname "$0")/.." && pwd)
FLINT=${FLINTVM_BIN:-$ROOT/target/release/flintvm}
FLINTD=${FLINTD_BIN:-$ROOT/target/release/flintvmd}
VMM=${FLINTVM_VMM_BIN:-$ROOT/target/release/flintvm-vmm}
KERNEL=${FLINTVM_KERNEL:-$HOME/flint/assets/vmlinux-flint}
AGENT=${FLINTVM_AGENT:-$ROOT/dist/flint-agent-aarch64}
IMG=${FLINTVM_VIRTIOFS_IMAGE:-}
BENCH=0
[ "${1:-}" = "--bench" ] && BENCH=1

fail() { echo "FAIL  $*" >&2; exit 1; }
pass() { echo "PASS  $*"; }
[ "$(uname -s)" = Darwin ] || fail "run this on the macOS testbed"
for f in "$FLINT" "$FLINTD" "$VMM" "$KERNEL"; do
  [ -f "$f" ] && [ -x "$f" ] || fail "missing executable/asset: $f"
done
for f in "$AGENT" ${IMG:+"$IMG"}; do
  [ -f "$f" ] || fail "missing asset: $f"
done

TMP=$(mktemp -d "${TMPDIR:-/tmp}/flint-vfs.XXXXXX")
export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_SYSTEM=/dev/null GIT_TERMINAL_PROMPT=0
export FLINTVM_DATA_DIR="$TMP/data"
export FLINTVM_SOCKET="$TMP/data/flintvmd.sock"
export FLINTVM_IMAGE_STORE="$TMP/images"
export FLINTVM_KERNEL="$KERNEL"
export FLINTVM_AGENT="$AGENT"
export FLINTVM_VMM="$VMM"
export FLINTVMD="$FLINTD"
SHARE="$TMP/share"
RO="$TMP/ro"
mkdir -p "$SHARE" "$RO"
printf 'host-original\n' > "$SHARE/host.txt"
printf 'readonly-data\n' > "$RO/ro.txt"

cleanup() {
  "$FLINT" daemon stop >/dev/null 2>&1 || true
  for sig in TERM KILL; do
    for pid in $(pgrep -f "$TMP/data/vms" 2>/dev/null); do
      kill "-$sig" "$pid" 2>/dev/null || true
    done
    [ "$sig" = TERM ] && sleep 0.2
  done
  [ "${KEEP:-0}" = 1 ] || rm -rf "$TMP"
}
trap cleanup EXIT INT TERM

codesign -s - -f --entitlements "$ROOT/flint.entitlements" "$VMM" >/dev/null 2>&1 || true

# A real source tree on the host for `git status` in the guest.
if git -C "$ROOT" rev-parse --git-dir >/dev/null 2>&1; then
  mkdir -p "$SHARE/repo"
  git -C "$ROOT" archive HEAD | tar -x -C "$SHARE/repo" || fail "host repo archive"
  (cd "$SHARE/repo" && git init -q && git -c user.email=t@e -c user.name=t -c commit.gpgsign=false \
    add -A && git -c user.email=t@e -c user.name=t -c commit.gpgsign=false commit -qm snapshot) \
    || fail "host repo commit"
else
  mkdir -p "$SHARE/repo"
  for i in $(seq 1 200); do echo "file $i" > "$SHARE/repo/f$i.txt"; done
  (cd "$SHARE/repo" && git init -q && git -c user.email=t@e -c user.name=t -c commit.gpgsign=false \
    add -A && git -c user.email=t@e -c user.name=t -c commit.gpgsign=false commit -qm snapshot) \
    || fail "host repo commit"
fi

"$FLINT" daemon start >/dev/null || fail "daemon start"
if [ -n "${FLINTVM_VIRTIOFS_IMAGE:-}" ]; then
  # An imported disk keeps the agent baked into it, so it must come from this flint.
  "$FLINT" images import fstest "$IMG" >/dev/null 2>&1 || fail "images import $IMG"
else
  # Build the fixture with this flint so it always carries the current agent.
  printf 'FROM alpine:3.21\nRUN apk add --no-cache git\n' > "$TMP/Flintfile"
  "$FLINT" build -f "$TMP/Flintfile" -t fstest >"$TMP/build.log" 2>&1 \
    || { tail -20 "$TMP/build.log" >&2; fail "build fstest fixture"; }
fi

# ---------------------------------------------------------------------------
echo "== non-detached flintvm run -v (guest mutations visible on host)"
OUT=$("$FLINT" run -v "$SHARE:/work" -v "$RO:/ro:ro" fstest -- sh -c '
  set -e
  echo "host=$(cat /work/host.txt)"
  echo "ro=$(cat /ro/ro.txt)"
  echo guest-made > /work/guest.txt
  mkdir /work/d
  echo inner > /work/d/f
  ln -s host.txt /work/link
  chmod 640 /work/host.txt
  mv /work/guest.txt /work/moved.txt
  cat /work/link
  rm /work/d/f && rmdir /work/d
  echo try > /ro/x 2>/dev/null && exit 9 || echo "ro-write-failed"
' 2>&1) || fail "flintvm run -v failed: $OUT"
echo "$OUT" | grep -q 'host=host-original' || fail "guest read host file: $OUT"
echo "$OUT" | grep -q 'readonly-data' || fail "guest read ro share: $OUT"
echo "$OUT" | grep -q 'ro-write-failed' || fail "ro share accepted a write: $OUT"
[ "$(cat "$SHARE/moved.txt")" = guest-made ] || fail "guest write/rename not on host"
[ -L "$SHARE/link" ] && [ "$(readlink "$SHARE/link")" = host.txt ] || fail "symlink not on host"
[ "$(stat -f '%Sp' "$SHARE/host.txt")" = "-rw-r-----" ] || fail "chmod not on host"
[ ! -e "$SHARE/guest.txt" ] && [ ! -e "$SHARE/d" ] && [ ! -e "$RO/x" ] || fail "delete leaked"
pass "guest create/read/write/rename/delete/symlink/chmod visible on host, ro enforced"

# ---------------------------------------------------------------------------
echo "== detached VM: host->guest, git, snapshot/fork"
"$FLINT" run -d --name fs1 -v "$SHARE:/work" -v "$RO:/ro:ro" fstest >/dev/null || fail "run -d"
printf 'host-after-boot\n' > "$SHARE/after.txt"
GOT=$("$FLINT" exec fs1 -- cat /work/after.txt) || fail "guest read host-created file"
[ "$GOT" = host-after-boot ] || fail "host->guest file content: $GOT"
pass "host-created file immediately visible in guest"

# git init && git status in the guest on a fresh shared repo
GOUT=$("$FLINT" exec fs1 -- sh -c '
  set -e
  mkdir -p /work/guestrepo && cd /work/guestrepo
  git init -q
  git config user.email g@g && git config user.name g
  echo hello > a.txt && git add a.txt && git commit -qm init
  git status --porcelain
  test -d .git && echo git-ok
' 2>&1) || fail "guest git init/status failed: $GOUT"
echo "$GOUT" | grep -q git-ok || fail "guest git init output: $GOUT"
git -C "$SHARE/guestrepo" log --oneline -1 >/dev/null || fail "host cannot read guest-created git repo"
[ -z "$(git -C "$SHARE/guestrepo" status --porcelain)" ] || fail "host git status dirty"
pass "git init && git status in guest on shared repo"

SNAP=$("$FLINT" snapshot fs1 --name base 2>&1) || fail "snapshot: $SNAP"
echo "$SNAP" | sed 's/^/      /'
set +e
FOUT=$("$FLINT" fork fs1 --name fdeny 2>&1); FC=$?
set -e
[ "$FC" -ne 0 ] || fail "fork with writable share should be refused"
echo "$FOUT" | grep -q "allow-shared-writes" || fail "fork refusal hint missing: $FOUT"
pass "fork with writable share refused without --allow-shared-writes"

"$FLINT" fork fs1 --name fok --allow-shared-writes >/dev/null || fail "fork --allow-shared-writes"
FREAD=$("$FLINT" exec fok -- sh -c 'cat /work/moved.txt; echo clone-wrote > /work/from-clone.txt; cat /ro/ro.txt' 2>&1) \
  || fail "exec in forked VM: $FREAD"
echo "$FREAD" | grep -q 'guest-made' || fail "fork did not keep share: $FREAD"
echo "$FREAD" | grep -q 'readonly-data' || fail "fork lost ro share: $FREAD"
[ "$(cat "$SHARE/from-clone.txt")" = clone-wrote ] || fail "forked guest write not on host"
pass "fork --allow-shared-writes restores the mounted share (same nodeids/handles)"

# Direct VMM restore requires the same shares.
VMSTORE=$(ls -d "$TMP"/data/vms/*/snapshots/base 2>/dev/null | head -1)
[ -n "$VMSTORE" ] || fail "snapshot dir not found"
VMSTORE=${VMSTORE%/snapshots/base}
set +e
ROUT=$("$VMM" --restore base --store "$VMSTORE" --name rtest --net user \
  --vsock-uds "$TMP/r.sock" --control-sock "$TMP/rc.sock" --console-log "$TMP/r.log" 2>&1); RC=$?
WOUT=$("$VMM" --restore base --store "$VMSTORE" --name rtest2 --net user --share "vol0=$SHARE:ro" \
  --vsock-uds "$TMP/r2.sock" --control-sock "$TMP/rc2.sock" --console-log "$TMP/r2.log" 2>&1); WC=$?
set -e
[ "$RC" -ne 0 ] && echo "$ROUT" | grep -q "snapshot contains virtio-fs share" || fail "restore without share: $ROUT"
[ "$WC" -ne 0 ] && echo "$WOUT" | grep -q "same mode" || fail "restore with wrong mode: $WOUT"
pass "direct restore refuses missing or mismatched shares"

# ---------------------------------------------------------------------------
if [ "$BENCH" = 1 ]; then
  echo "== benchmark (guest shell loop, guest ext4 vs shared)"
  cat > "$SHARE/bench.sh" <<'BENCH'
#!/bin/sh
# Runs inside the guest. Prints RESULT lines. Host load is recorded outside.
set -eu
now_ms() { awk '{printf "%.0f", $1*1000}' /proc/uptime; }
el() { awk -v a="$1" -v b="$2" 'BEGIN{printf "%.0f", b-a}'; }
mk10k() {
  d=$1
  rm -rf "$d"; mkdir -p "$d"
  t0=$(now_ms)
  i=0
  while [ $i -lt 10000 ]; do echo x > "$d/f$i"; i=$((i+1)); done
  t1=$(now_ms)
  echo "create10k_ms=$(el "$t0" "$t1")"
  t0=$(now_ms)
  r=0
  while [ $r -lt 5 ]; do du -sk "$d" >/tmp/du.$$ 2>/dev/null || true; r=$((r+1)); done
  t1=$(now_ms)
  echo "du5x_ms=$(el "$t0" "$t1") du_kb=$(awk '{print $1}' /tmp/du.$$)"
}
io_bench() {
  d=$1
  rm -f "$d/w.bin" /tmp/ddw.$$ /tmp/ddr.$$
  r=0
  while [ $r -lt 3 ]; do
    timeout 30 dd if=/dev/zero of="$d/w.bin" bs=1M count=64 conv=fsync 2>>/tmp/ddw.$$
    r=$((r+1))
  done
  r=0
  while [ $r -lt 5 ]; do
    timeout 30 dd if="$d/w.bin" of=/dev/null bs=1M iflag=direct 2>>/tmp/ddr.$$
    r=$((r+1))
  done
  awk '/copied/{s+=$5;n++} END{printf "write_mibs=%.1f", 64*(n/s)}' /tmp/ddw.$$
  awk '/copied/{s+=$5;n++} END{printf " read_direct_mibs=%.1f\n", 64*(n/s)}' /tmp/ddr.$$
  rm -f "$d/w.bin"
}
git_status() {
  repo=$1
  n=0
  t0=$(now_ms)
  while [ $n -lt 20 ]; do
    git -C "$repo" status --porcelain >/dev/null
    n=$((n+1))
  done
  t1=$(now_ms)
  awk -v a="$t0" -v b="$t1" 'BEGIN{printf "git_status_ms=%.1f\n", (b-a)/20}'
}
echo "KERNEL=$(uname -r) REPO_FILES=$(git -C /work/repo ls-files | wc -l)"
echo "SHARED_FILES=$(mk10k /work/bench10k | tr '\n' ' ')"
echo "EXT4_FILES=$(mk10k /root/bench10k | tr '\n' ' ')"
echo "SHARED_IO=$(io_bench /work/bench10k)"
echo "EXT4_IO=$(io_bench /root/bench10k)"
rm -rf /root/repo-ext4
cp -a /work/repo /root/repo-ext4
echo "SHARED_GIT=$(git_status /work/repo)"
echo "EXT4_GIT=$(git_status /root/repo-ext4)"
BENCH
  BOUT=$("$FLINT" exec fs1 -- sh /work/bench.sh 2>&1) || fail "benchmark failed: $BOUT"
  echo "$BOUT"
fi

"$FLINT" rm -f fs1 fok fdeny 2>/dev/null || true
"$FLINT" daemon stop >/dev/null 2>&1 || true
echo "all virtio-fs checks passed"
