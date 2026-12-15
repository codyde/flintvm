#!/usr/bin/env bash
# Cross-store import on real HVF: a flint 0.1-layout store (what a
# `hatchway hosts connect` host keeps privately) with a stopped VM, a
# snapshot and an imported image moves into an isolated flintvmd; the VM
# boots and its data is there. Temp stores only: never point this at
# ~/Library/Application Support/hatchway-host.
#
#   cargo build -p flintd -p flint-vmm-bin && cargo build -p flintd --example v01-store
#   codesign -s - -f --entitlements flint.entitlements target/debug/flintvm-vmm
#   FLINT_AGENT=… tests/import-v01-mac.sh
set -euo pipefail
FLINT="${FLINT_DIR:-$(cd "$(dirname "$0")/.." && pwd)}"
FVD="$FLINT/target/debug/flintvmd"
VMM="$FLINT/target/debug/flintvm-vmm"
V01="$FLINT/target/debug/examples/v01-store"
AGENT="${FLINT_AGENT:-$FLINT/dist/flint-agent-aarch64}"
E2="${E2FSPROGS:-/opt/homebrew/opt/e2fsprogs/sbin}"
KERNEL="${KERNEL:-$(ls "$HOME"/.flintvm/kernels/flint-kernel-* | head -1)}"
BASE="${BASE_EXT4:-$HOME/.flintvm/images/images/docker.io_library_alpine_3.21/rootfs.ext4}"
LOAD=$(sysctl -n vm.loadavg | awk '{print int($2)}')
[ "$LOAD" -le 40 ] || { echo "load $LOAD is above 40: backing off"; exit 75; }
W=$(mktemp -d /tmp/flintvm-import.XXXXXX)
case "$W" in *hatchway-host*) exit 1 ;; esac
PID=""
cleanup() {
  local rc=$?
  set +e
  if [ -n "$PID" ]; then
    curl -s --unix-socket "$W/new/flintvmd.sock" -X POST http://x/v1/shutdown >/dev/null 2>&1
    sleep 2
    kill "$PID" 2>/dev/null
  fi
  rm -rf "$W"
  exit $rc
}
trap cleanup EXIT
ok() { printf '   ok  %s\n' "$*"; }
die() { printf '   FAIL %s\n' "$*" >&2; exit 1; }
api() { curl -sS --max-time 120 --unix-socket "$W/new/flintvmd.sock" -X "$1" "http://flintvmd$2" ${3:+-H 'Content-Type: application/json' -d "$3"}; }
out() { python3 -c 'import json,sys,base64
for l in sys.stdin:
    f=json.loads(l)
    if "data" in f: sys.stdout.write(base64.b64decode(f["data"]).decode())'; }

echo "== a flint 0.1 store with a stopped VM, a snapshot and an imported image"
cp -c "$BASE" "$W/disk.img" && chmod u+w "$W/disk.img"
echo "written in a flint 0.1 store $(date -u +%FT%TZ)" >"$W/marker"
printf 'cd /root\nwrite %s imported-marker\n' "$W/marker" >"$W/debugfs.cmd"
"$E2/debugfs" -w -f "$W/debugfs.cmd" "$W/disk.img" >/dev/null 2>&1
cp -c "$BASE" "$W/image.ext4"
"$V01" "$W/old" "$W/disk.img" "$KERNEL" "$W/image.ext4" old-box >/dev/null
ok "$(sqlite3 "$W/old/state.db" "select name||' '||state from vms") · snapshot $(sqlite3 "$W/old/state.db" "select name from snapshots") · kernel share/flint/vmlinux"

echo "== an isolated flintvmd (temp data dir)"
mkdir -p "$W/new"
FLINTVM_DATA_DIR="$W/new" FLINTVM_IMAGE_STORE="$W/new/images" FLINTVM_RUN_DIR="$W/run" \
  FLINTVM_VMM="$VMM" FLINTVM_AGENT="$AGENT" "$FVD" serve --socket "$W/new/flintvmd.sock" >"$W/flintvmd.log" 2>&1 &
PID=$!
for _ in $(seq 1 50); do api GET /v1/info >/dev/null 2>&1 && break; sleep 0.2; done
ok "up"

echo "== import"
T=$(python3 -c 'import time; print(time.time())')
api POST /v1/vms/import "{\"data_dir\":\"$W/old\",\"vms\":[\"old-box\"]}" >"$W/import.json"
T2=$(python3 -c 'import time; print(time.time())')
python3 - "$W/import.json" <<'PY' || { cat "$W/import.json"; die import; }
import json, sys
r = json.load(open(sys.argv[1]))
v = r["imported"][0]
print("   ok  %s: %d snapshot, image %s copied=%s, kernel .../%s" % (
    v["name"], v["snapshots"], v["image"], v["image_copied"], v["kernel"].split("/")[-1]))
for n in r["notes"]:
    print("   note", n)
PY
echo "RESULT import_s=$(python3 -c "print(f'{$T2 - $T:.2f}')")"
api GET /v1/vms/old-box | python3 -c 'import json,sys; v=json.load(sys.stdin); assert "/old/" not in v["rootfs"]+v["kernel"]+v["vm_dir"], v; print("   ok  paths rewritten into the new store")'
sqlite3 "$W/old/state.db" "select labels from vms" | grep -q flint.moved_to || die "source not marked"
[ -f "$W/old/vms/0a1b2c3d4e5f/disk.img" ] || die "source disk gone"
ok "source row marked moved, source files kept"

echo "== boot on HVF and read the data"
T=$(python3 -c 'import time; print(time.time())')
api POST /v1/vms/old-box/start >/dev/null
T2=$(python3 -c 'import time; print(time.time())')
echo "RESULT boot_s=$(python3 -c "print(f'{$T2 - $T:.2f}')")"
api POST /v1/vms/old-box/exec '{"argv":["sh","-c","uname -sr; cat /root/imported-marker"]}' | out | tee "$W/exec.out" | sed 's/^/   | /'
grep -q "written in a flint 0.1 store" "$W/exec.out" || die "the marker is not in the imported VM"
ok "the imported VM boots and has its data"
api DELETE "/v1/vms/old-box?force=1" >/dev/null
echo "IMPORT HVF PASSED"
