#!/bin/bash
# End-to-end test for flint-agent on an Apple silicon host.
#
#   crates/flint-agent/scripts/e2e.sh
#
# Builds the static guest agent and the host client, puts the agent at
# /sbin/flint-agent in a fresh Alpine 256 MiB ext4 image, boots it with
# flintvm-vmm and exercises every protocol op. Prints a PASS/FAIL line per check
# and exits non-zero on the first failure.
#
# Overrides: FLINTVM_ASSETS, FLINTVM_VMM, WORK, KEEP=1 (do not delete WORK).
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/../../.." && pwd)
FLINTVM_ASSETS=${FLINTVM_ASSETS:-$HOME/flint/assets}
# Outside ~/flint/work/agent: tools/m1-sync clears everything but target/ there.
WORK=${WORK:-$HOME/flint/work/agent-e2e}
VMM=${FLINTVM_VMM:-$HOME/flint/work/main/target/release/flintvm-vmm}
MKE2FS=${MKE2FS:-/opt/homebrew/opt/e2fsprogs/sbin/mke2fs}
CLIENT=$ROOT/target/release/flint-agent-client
AGENT=$ROOT/dist/flint-agent-aarch64
IMG=$WORK/alpine-agent.ext4
VSOCK=$WORK/v.sock
CONTROL=$WORK/c.sock
NAME=a1
# Every client call is bounded, so a stalled vsock operation fails the test
# instead of hanging the run.
TMO=${E2E_TIMEOUT:-30}
C() { "$CLIENT" --uds "$VSOCK" --timeout "$TMO" "$@"; }

say() { printf '\n== %s\n' "$*"; }
ok() { printf 'PASS  %s\n' "$*"; }
die() { printf 'FAIL  %s\n' "$*" >&2; exit 1; }

[ "$(uname -s)" = Darwin ] || die "run this on the macOS testbed"
[ -f "$FLINTVM_ASSETS/vmlinux" ] || die "missing $FLINTVM_ASSETS/vmlinux"
[ -f "$FLINTVM_ASSETS/alpine.tgz" ] || die "missing $FLINTVM_ASSETS/alpine.tgz"
[ -x "$MKE2FS" ] || die "missing $MKE2FS"
mkdir -p "$WORK"
rm -f "$VSOCK" "$CONTROL" "${VSOCK}_5253"
VMM_PID=
READY_PID=
FWD_PID=
cleanup() {
  for pid in "${FWD_PID:-}" "${READY_PID:-}" "${VMM_PID:-}"; do
    if [ -n "$pid" ] && kill -0 "$pid" 2>/dev/null; then
      kill "$pid" 2>/dev/null || true
      wait "$pid" 2>/dev/null || true
    fi
  done
  [ "${KEEP:-0}" = 1 ] || rm -rf "$WORK/rootfs" "$WORK/big.bin" "$WORK/copy.bin" \
    "$WORK/out.txt" "$WORK/err.txt" "$WORK/stdin.txt" "$WORK/ready.log" "$WORK/fwd.log"
}
trap cleanup EXIT

say "build guest agent (reproducible dist)"
"$ROOT/crates/flint-agent/scripts/build-agent.sh" -q -j 4 | sed 's/^/      /'
[ -x "$AGENT" ] || die "agent binary missing at dist/flint-agent-aarch64"
file "$AGENT" | sed 's/^/      /'

say "build host client"
(cd "$ROOT" && cargo build -q -j 4 --release -p flint-agent-client)

if [ ! -x "$VMM" ]; then
  say "build flintvm-vmm from this worktree"
  (cd "$ROOT" && cargo build -q -j 4 --release -p flint-vmm-bin)
  codesign -s - -f --entitlements "$ROOT/flint.entitlements" \
    "$ROOT/target/release/flintvm-vmm" >/dev/null
  VMM=$ROOT/target/release/flintvm-vmm
fi
say "VMM: $(basename "$VMM")"

say "build 256 MiB rootfs with /sbin/flint-agent"
rm -rf "$WORK/rootfs"
mkdir -p "$WORK/rootfs"
tar -xzf "$FLINTVM_ASSETS/alpine.tgz" -C "$WORK/rootfs"
install -m 0755 "$AGENT" "$WORK/rootfs/sbin/flint-agent"
rm -f "$IMG"
"$MKE2FS" -q -F -t ext4 -d "$WORK/rootfs" "$IMG" 256M
printf '      image %s MiB\n' "$(( $(stat -f%z "$IMG") / 1048576 ))"
ok "image built"

say "listen for readiness events (guest -> host 5253)"
"$CLIENT" --uds "$VSOCK" --timeout 180 ready-listen --expect 2 >"$WORK/ready.log" 2>&1 &
READY_PID=$!
for _ in $(seq 1 100); do
  [ -S "${VSOCK}_5253" ] && break
  sleep 0.05
done
[ -S "${VSOCK}_5253" ] || die "readiness listener did not bind ${VSOCK}_5253"

say "boot VM (init=/sbin/flint-agent)"
"$VMM" --mem 512 --store "$WORK/vmstore" --name "$NAME" \
  --vsock-uds "$VSOCK" --control-sock "$CONTROL" \
  --append "init=/sbin/flint-agent flint.hostname=demo" \
  "$FLINTVM_ASSETS/vmlinux" "$IMG" </dev/null >"$WORK/vmm.log" 2>&1 &
VMM_PID=$!
trap cleanup EXIT

READY=
for _ in $(seq 1 150); do
  if grep -q FLINT_AGENT_READY "$WORK/vmm.log" 2>/dev/null; then READY=$(grep FLINT_AGENT_READY "$WORK/vmm.log" | tail -1); break; fi
  if ! kill -0 "$VMM_PID" 2>/dev/null; then echo "--- vmm.log"; tail -40 "$WORK/vmm.log"; die "VMM exited during boot"; fi
  sleep 0.2
done
[ -n "$READY" ] || { echo "--- vmm.log"; tail -40 "$WORK/vmm.log"; die "no FLINT_AGENT_READY line"; }
ok "guest announced: $READY"

say "ping"
for _ in $(seq 1 100); do
  if C ping 2>/dev/null; then break; fi
  sleep 0.1
done
C ping | tee "$WORK/ping.txt" | grep -q 'version=0.3.11' || die "ping"
ok "ping answered on vsock 5252"

say "PID 1 state (hostname, pid 1, mounts, lo)"
C exec -- sh -c \
  'echo "pid1=$(cat /proc/1/comm) host=$(hostname)"; grep -E " /(dev|proc|sys|run|tmp) " /proc/mounts | cut -d" " -f2,3; ip -o link show lo 2>/dev/null || cat /sys/class/net/lo/operstate'

say "configure hostname at runtime"
C configure --hostname demo2
HOST_NOW=$(C exec -- hostname)
[ "$HOST_NOW" = demo2 ] || die "configure hostname gave $HOST_NOW"
ok "configure set hostname to demo2"

say "agent --version"
VER=$(C exec -- /sbin/flint-agent --version)
echo "      $VER"
[ "$VER" = "flint-agent 0.3.11" ] || die "unexpected --version output: $VER"
ok "flint-agent --version"

say "exec uname -a"
C exec -- uname -a

say "exec streams and exit code"
set +e
C exec -- sh -c 'echo out; echo err >&2; exit 3' \
  >"$WORK/out.txt" 2>"$WORK/err.txt"
CODE=$?
set -e
cat "$WORK/out.txt" "$WORK/err.txt" | sed 's/^/      /'
[ "$CODE" = 3 ] || die "expected exit 3, got $CODE"
[ "$(cat "$WORK/out.txt")" = out ] || die "stdout not separated: $(cat "$WORK/out.txt")"
[ "$(cat "$WORK/err.txt")" = err ] || die "stderr not separated: $(cat "$WORK/err.txt")"
ok "exit code 3 propagated, stdout/stderr separated"

say "PTY exec of tty"
PTY_OUT=$(C exec --tty --rows 30 --cols 100 -- tty)
echo "      $PTY_OUT"
case "$PTY_OUT" in *"/dev/pts/"*) ok "PTY allocated" ;; *) die "no PTY: $PTY_OUT" ;; esac

say "exec env/cwd, user and stdin"
CMB=$(printf '/tmp\nbar')
CMB_OUT=$(C exec --cwd /tmp --env FOO=bar -- sh -c 'pwd; echo $FOO')
[ "$CMB_OUT" = "$CMB" ] || die "env/cwd output: $CMB_OUT"
UID_OUT=$(C exec --user nobody -- id -u)
[ "$UID_OUT" = 65534 ] || die "--user nobody gave uid $UID_OUT"
printf 'demo\n' >"$WORK/stdin.txt"
STDIN_OUT=$(C exec --stdin "$WORK/stdin.txt" -- cat)
[ "$STDIN_OUT" = demo ] || die "--stdin cat gave $STDIN_OUT"
ok "cwd/env, --user nobody (uid 65534) and --stdin all work"

say "tcp_connect: host 18080 -> guest HTTP server 8081"
# The Alpine minirootfs has no httpd applet; a one-request-per-iteration nc
# responder is enough to prove the pipe.
C exec -- sh -c 'mkdir -p /tmp/www; printf "hello-from-guest\n" > /tmp/www/index.html; (while true; do { printf "HTTP/1.0 200 OK\r\nContent-Length: 17\r\nConnection: close\r\n\r\nhello-from-guest\n"; sleep 1; } | nc -l -p 8081 >/dev/null 2>&1; done) >/dev/null 2>&1 &' \
  || die "could not start the guest nc responder"
"$CLIENT" --uds "$VSOCK" forward --local 18080 --guest 8081 >"$WORK/fwd.log" 2>&1 &
FWD_PID=$!
for _ in $(seq 1 100); do
  grep -q listening "$WORK/fwd.log" 2>/dev/null && break
  sleep 0.05
done
grep -q listening "$WORK/fwd.log" || die "forwarder did not start: $(cat "$WORK/fwd.log")"
sed 's/^/      /' "$WORK/fwd.log"
# The one-shot nc responder needs a moment to (re)bind between connections;
# retry like a real client would.
fetch_guest() {
  local i out
  for i in $(seq 1 60); do
    out=$(curl -sS --max-time 5 http://127.0.0.1:18080/ 2>/dev/null) || true
    if [ "$out" = hello-from-guest ]; then printf '%s' "$out"; return 0; fi
    sleep 0.1
  done
  return 1
}
BODY=$(fetch_guest) || die "curl through forwarder never returned the body"
BODY2=$(fetch_guest) || die "second curl through forwarder never returned the body"
echo "      curl: $BODY"
echo "      curl: $BODY2"
kill "$FWD_PID" 2>/dev/null || true
wait "$FWD_PID" 2>/dev/null || true
FWD_PID=
ok "httpd reachable through tcp_connect (two connections)"

say "5 MiB write_file/read_file round trip"
dd if=/dev/urandom of="$WORK/big.bin" bs=1048576 count=5 2>/dev/null
C put "$WORK/big.bin" /tmp/big.bin
C get /tmp/big.bin "$WORK/copy.bin"
HOST_SHA=$(shasum -a 256 "$WORK/big.bin" | cut -d' ' -f1)
COPY_SHA=$(shasum -a 256 "$WORK/copy.bin" | cut -d' ' -f1)
GUEST_SHA=$(C exec -- sha256sum /tmp/big.bin | cut -d' ' -f1)
echo "      host  $HOST_SHA"
echo "      copy  $COPY_SHA"
echo "      guest $GUEST_SHA"
[ "$HOST_SHA" = "$COPY_SHA" ] || die "downloaded copy differs from original"
[ "$HOST_SHA" = "$GUEST_SHA" ] || die "guest digest differs from host"
ok "5 MiB sha256 matches on host copy and inside the guest"

say "sync (clock + entropy)"
C sync
C exec -- date -u '+guest clock: %Y-%m-%dT%H:%M:%SZ'
ok "sync accepted"

say "readiness events (boot + post-sync)"
if ! wait "$READY_PID"; then
  cat "$WORK/ready.log" | sed 's/^/      /'
  READY_PID=
  die "readiness listener failed"
fi
READY_PID=
sed 's/^/      /' "$WORK/ready.log"
[ "$(grep -c '^ready version=' "$WORK/ready.log")" = 2 ] || die "expected 2 ready events"
R1=$(grep '^ready ' "$WORK/ready.log" | sed -n 1p)
R2=$(grep '^ready ' "$WORK/ready.log" | sed -n 2p)
B1=$(printf '%s' "$R1" | sed 's/.*boot_id=//')
B2=$(printf '%s' "$R2" | sed 's/.*boot_id=//')
U1=$(printf '%s' "$R1" | sed -E 's/.*uptime_ms=([0-9]+).*/\1/')
U2=$(printf '%s' "$R2" | sed -E 's/.*uptime_ms=([0-9]+).*/\1/')
[ -n "$B1" ] && [ "$B1" = "$B2" ] || die "boot_id mismatch: $B1 vs $B2"
[ "$U2" -ge "$U1" ] || die "uptime went backwards: $U1 -> $U2"
ok "boot and post-sync ready events share boot_id $B1"

say "exec round-trip latency (p50 over 50 runs of true)"
C bench --runs 50 --cmd true | tee "$WORK/bench.txt"

if [ "${E2E_STOP:-shutdown}" = sigterm ]; then
  say "SIGTERM to PID 1"
  C exec -- kill -TERM 1 || true
else
  say "shutdown"
  C shutdown || true
fi
for _ in $(seq 1 100); do
  kill -0 "$VMM_PID" 2>/dev/null || break
  sleep 0.1
done
if kill -0 "$VMM_PID" 2>/dev/null; then
  die "VMM still running 10s after shutdown"
fi
VMM_PID=
ok "guest powered off (${E2E_STOP:-shutdown}) and flintvm-vmm exited"

say "done"
echo "all checks passed"
