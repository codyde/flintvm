#!/usr/bin/env bash
# Processes the guest agent starts get only stdin/stdout/stderr, on real HVF
# in an isolated flintvmd (temp data dir and image store; the kernel is read
# from ~/.flintvm): `exec` (pipes and PTY), `exec -d`, a `run -d` service and
# an `--on-fork` hook each list /proc/self/fd and must see 0 1 2 (plus the
# directory fd `ls` opens itself, 3).
#
#   cargo build -p flint -p flintd -p flint-vmm-bin
#   codesign -s - -f --entitlements flint.entitlements target/debug/flintvm-vmm
#   crates/flint-agent/scripts/build-agent.sh
#   FLINT_AGENT=… tests/agent-fds-mac.sh
set -euo pipefail
FLINT="${FLINT_DIR:-$(cd "$(dirname "$0")/.." && pwd)}"
FV="$FLINT/target/debug/flintvm"
FVD="$FLINT/target/debug/flintvmd"
VMM="$FLINT/target/debug/flintvm-vmm"
AGENT="${FLINT_AGENT:-$FLINT/dist/flint-agent-aarch64}"
# An image baked with an older agent, shown for comparison (optional).
OLD_ROOTFS="${OLD_ROOTFS:-$HOME/.flintvm/images/images/docker.io_library_alpine_3.21/rootfs.ext4}"
LOAD=$(sysctl -n vm.loadavg | awk '{print int($2)}')
[ "$LOAD" -le 40 ] || { echo "load $LOAD is above 40: backing off"; exit 75; }
W=$(mktemp -d /tmp/flintvm-fds.XXXXXX)
PID=""
ok() { printf '   ok  %s\n' "$*"; }
die() { printf '   FAIL %s\n' "$*" >&2; exit 1; }
cleanup() {
  local rc=$?
  set +e
  if [ -n "$PID" ]; then
    "$FV" stop --all >/dev/null 2>&1
    curl -s --unix-socket "$FLINTVM_SOCKET" -X POST http://x/v1/shutdown >/dev/null 2>&1
    sleep 2
    kill "$PID" 2>/dev/null
  fi
  rm -rf "$W"
  exit $rc
}
trap cleanup EXIT
export FLINTVM_DATA_DIR="$W/data" FLINTVM_SOCKET="$W/data/flintvmd.sock" FLINTVM_IMAGE_STORE="$W/images" \
  FLINTVM_RUN_DIR="$W/run" FLINTVM_VMM="$VMM" FLINTVM_AGENT="$AGENT" NO_COLOR=1
mkdir -p "$W/data"
api() { curl -sS --max-time 120 --unix-socket "$FLINTVM_SOCKET" -X "$1" "http://flintvmd$2"; }
# The fd list a process saw: "0 1 2 3" (3 is ls's own directory fd).
check() {
  local what=$1 fds
  # (A PTY adds colors and script(1) a ^D: keep only the numbers.)
  fds=$(printf '%s' "$2" | sed $'s/\x1b\\[[0-9;]*m//g' | tr -c '0-9' ' ' | tr -s ' ' | sed 's/^ //; s/ $//')
  case "$fds" in
    "0 1 2" | "0 1 2 3") ok "$what: $fds" ;;
    *) die "$what saw fds: $fds" ;;
  esac
}
# Wait for a file in the VM and print it.
guest_file() {
  for _ in $(seq 1 50); do
    "$FV" exec "$1" -- cat "$2" 2>/dev/null && return 0
    sleep 0.2
  done
  die "$2 never appeared in $1"
}
LS='ls /proc/self/fd | tr "\n" " "'

echo "== isolated flintvmd, alpine pulled fresh (the new agent)"
"$FVD" serve --socket "$FLINTVM_SOCKET" >"$W/flintvmd.log" 2>&1 &
PID=$!
for _ in $(seq 1 50); do api GET /v1/info >/dev/null 2>&1 && break; sleep 0.2; done
"$FV" pull alpine:3.21 >/dev/null 2>&1
"$FV" run -d -n box alpine:3.21 >/dev/null

echo "== exec"
check "exec (pipes)" "$("$FV" exec box -- ls /proc/self/fd)"
check "exec sh -c" "$("$FV" exec box -- sh -c "$LS")"
if script -q /dev/null "$FV" exec -t box -- ls /proc/self/fd >"$W/tty" 2>&1 </dev/null; then
  check "exec -t (PTY)" "$(cat "$W/tty")"
else
  echo "note: exec -t needs a terminal here; the PTY path is covered by the agent's unit test"
fi

echo "== exec -d"
"$FV" exec -d box -- sh -c "$LS > /tmp/detached" >/dev/null
check "exec -d" "$(guest_file box /tmp/detached)"

echo "== run -d service"
"$FV" run -d -n svc alpine:3.21 -- sh -c "$LS > /tmp/service; exec sleep 3600" >/dev/null
check "run -d service" "$(guest_file svc /tmp/service)"

echo "== --on-fork hook"
"$FV" snapshot box --name s1 >/dev/null
"$FV" fork box --name clone --on-fork "$LS > /tmp/hook" >/dev/null
check "on-fork hook" "$(guest_file clone /tmp/hook)"
if [ -f "$OLD_ROOTFS" ]; then
  echo "== for comparison: an image baked with an older agent"
  cp -c "$OLD_ROOTFS" "$W/old.ext4"
  "$FV" images import oldalpine "$W/old.ext4" >/dev/null
  "$FV" run -d -n old oldalpine >/dev/null
  echo "   | exec ls -l /proc/self/fd (older agent):"
  "$FV" exec old -- ls -l /proc/self/fd | awk 'NR>1 {print "   |   " $(NF-2), $(NF-1), $NF}'
fi
echo "AGENT FDS HVF PASSED"
