#!/usr/bin/env bash
# VM disks grown at create, on real HVF, in an isolated flintvmd (temp data
# dir and image store; the kernel is read from ~/.flintvm):
#   run --disk 8g alpine → df shows ~8G; a restart and a fork keep it; a
#   different fork size is refused; an image with an older agent is refused
#   instead of booting with a tiny disk; a plugin VM gets its manifest
#   default and is capped at max_disk_gib.
#
#   cargo build -p flint -p flintd -p flint-vmm-bin
#   codesign -s - -f --entitlements flint.entitlements target/debug/flintvm-vmm
#   crates/flint-agent/scripts/build-agent.sh      # the agent with grow-root
#   FLINT_AGENT=… tests/disk-grow-mac.sh
set -euo pipefail
FLINT="${FLINT_DIR:-$(cd "$(dirname "$0")/.." && pwd)}"
FV="$FLINT/target/debug/flintvm"
FVD="$FLINT/target/debug/flintvmd"
VMM="$FLINT/target/debug/flintvm-vmm"
AGENT="${FLINT_AGENT:-$FLINT/dist/flint-agent-aarch64}"
OLD_ROOTFS="${OLD_ROOTFS:-$HOME/.flintvm/images/images/docker.io_library_alpine_3.21/rootfs.ext4}"
LOAD=$(sysctl -n vm.loadavg | awk '{print int($2)}')
[ "$LOAD" -le 40 ] || { echo "load $LOAD is above 40: backing off"; exit 75; }
W=$(mktemp -d /tmp/flintvm-disk.XXXXXX)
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
api() { curl -sS --max-time 120 --unix-socket "$FLINTVM_SOCKET" -X "$1" "http://flintvmd$2" ${3:+-H 'Content-Type: application/json' -d "$3"}; }
# Root filesystem size in GiB, as the guest sees it.
root_gib() { "$FV" exec "$1" -- df -k / | awk 'NR==2 {printf "%.1f", $2/1048576}'; }

echo "== isolated flintvmd, alpine pulled fresh (the agent with grow-root)"
"$FVD" serve --socket "$FLINTVM_SOCKET" >"$W/flintvmd.log" 2>&1 &
PID=$!
for _ in $(seq 1 50); do api GET /v1/info >/dev/null 2>&1 && break; sleep 0.2; done
"$FV" pull alpine:3.21 >/dev/null
BASE=$(api GET /v1/images | python3 -c 'import json,sys; i=[x for x in json.load(sys.stdin)["images"] if "alpine" in x["reference"]][0]; print(i["size_bytes"]/2**30)')
ok "alpine:3.21 image disk: ${BASE} GiB"

echo "== run --disk 8g alpine -- df -h /"
T=$(python3 -c 'import time; print(time.time())')
"$FV" run -d -n big --disk 8g alpine:3.21 >/dev/null
T2=$(python3 -c 'import time; print(time.time())')
"$FV" exec big -- df -h / | sed 's/^/   | /'
G=$(root_gib big)
python3 -c "import sys; sys.exit(0 if 7.5 <= $G <= 8.0 else 1)" || die "root is $G GiB, not ~8"
echo "RESULT create_8g_s=$(python3 -c "print(f'{$T2 - $T:.2f}')")"
grep -o "grew / from [0-9]* MiB to [0-9]* MiB" "$W/data/vms/"*/console.log | head -1 | sed 's/^.*console.log:/   | console: /'
"$FV" inspect big | grep -E "^\s*disk" | sed 's/^/   | /'
ok "root filesystem ${G} GiB"
"$FV" stop big >/dev/null && "$FV" start big >/dev/null
[ "$(root_gib big)" = "$G" ] || die "size changed after a restart"
ok "a restart keeps it"

echo "== snapshot and fork keep it"
"$FV" snapshot big --name s1 >/dev/null
"$FV" fork big --name clone >/dev/null
[ "$(root_gib clone)" = "$G" ] || die "the clone's root is $(root_gib clone) GiB"
CLONE_DISK=$(api GET /v1/vms/clone | python3 -c 'import json,sys; print(json.load(sys.stdin)["rootfs"])')
# A clone restored from a snapshot runs from that snapshot's directory.
[ -d "$CLONE_DISK" ] && CLONE_DISK="$CLONE_DISK/disk.img"
[ "$(stat -f %z "$CLONE_DISK")" = $((8 << 30)) ] || { ls -la "$(dirname "$CLONE_DISK")"; echo "rootfs=$CLONE_DISK"; die "the clone's disk file is not 8 GiB"; }
ok "the clone's root is ${G} GiB (disk file 8 GiB)"
if "$FV" fork big --name bigger --disk 16g >"$W/err" 2>&1; then die "a 16g fork was accepted"; fi
grep -q "clones keep their snapshot's disk (8 GiB)" "$W/err" || { cat "$W/err"; die "fork refusal"; }
ok "fork --disk 16g refused: $(head -1 "$W/err")"

echo "== an image whose agent predates grow-root"
if [ -f "$OLD_ROOTFS" ]; then
  cp -c "$OLD_ROOTFS" "$W/old.ext4"
  "$FV" images import oldalpine "$W/old.ext4" >/dev/null
  if "$FV" run -d -n tiny --disk 12g oldalpine >"$W/err" 2>&1; then
    if "$FV" exec tiny -- true >/dev/null 2>&1 && [ "$(root_gib tiny)" = "12.0" ]; then
      echo "note: that image's agent already grows disks; nothing to refuse"
    else
      die "an old agent booted with a small disk"
    fi
  else
    grep -q "predates disk growing" "$W/err" || { cat "$W/err"; die "old-agent refusal"; }
    ok "refused: $(head -1 "$W/err" | cut -c1-140)"
  fi
else
  echo "note: no older image at $OLD_ROOTFS; skipping"
fi

echo "== a plugin VM: manifest default 3 GiB, capped at 4"
ROOTFS=$(api GET /v1/images | python3 -c 'import json,sys; print([x for x in json.load(sys.stdin)["images"] if "alpine" in x["reference"]][0]["rootfs"])')
cp -c "$ROOTFS" "$W/runner.ext4"
SHA=$(shasum -a 256 "$W/runner.ext4" | cut -d' ' -f1)
python3 - "$FLINTVM_SOCKET" "$W/runner.ext4" "$SHA" <<'PY'
import json, socket, sys
main, path, sha = sys.argv[1:]
INST = "i_0123456789abcdef"
def http(s, method, url, body=None):
    b = json.dumps(body).encode() if body is not None else b""
    s.sendall(f"{method} {url} HTTP/1.1\r\nHost: x\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {len(b)}\r\n\r\n".encode() + b)
    data = b""
    while True:
        c = s.recv(65536)
        if not c: break
        data += c
    head, _, body = data.partition(b"\r\n\r\n")
    if b"chunked" in head.lower():
        out = b""
        while body:
            n, _, body = body.partition(b"\r\n")
            n = int(n.split(b";")[0] or b"0", 16)
            if n == 0: break
            out += body[:n]; body = body[n + 2:]
        body = out
    return int(head.split()[1]), body
def main_api(m, u, b=None):
    s = socket.socket(socket.AF_UNIX); s.connect(main); return http(s, m, u, b)
st, _ = main_api("POST", "/v1/plugins/images", {"installation": INST, "alias": "runner", "path": path, "sha256": sha})
assert st == 201, st
grants = {"operations": ["health", "vm.create", "vm.exec", "vm.remove", "vm.list"], "max_vms": 2,
          "max_cpus_per_vm": 2, "max_total_mem_mib": 2048, "images": {"runner": sha}, "egress": ["none"],
          "default_image": "runner", "default_egress": "none", "max_disk_gib": 4, "default_disk_gib": 3}
st, b = main_api("POST", "/v1/plugins/sessions", {"installation": INST, "plugin": "p", "release": 1, "service": "s", "grants": grants})
sess = json.loads(b)
def p(m, u, body=None):
    s = socket.socket(socket.AF_UNIX); s.connect(sess["socket"])
    s.sendall(f"FLINTVM-CAP {sess['token']}\n".encode())
    line = b""
    while not line.endswith(b"\n"): line += s.recv(1)
    return http(s, m, u, body)
st, b = p("POST", "/v1/vms", {"name": "pbox", "mem_mib": 512})
vm = json.loads(b)
assert st == 201, b
st, b = p("POST", "/v1/vms/pbox/exec", {"argv": ["df", "-k", "/"]})
import base64
out = "".join(base64.b64decode(json.loads(l)["data"]).decode() for l in b.decode().splitlines() if '"data"' in l)
gib = int(out.splitlines()[1].split()[1]) / 1048576
print(f"   ok  plugin VM without a size: disk_gib={vm['disk_gib']}, root {gib:.1f} GiB (manifest default)")
assert vm["disk_gib"] == 3 and 2.7 <= gib <= 3.0, (vm, gib)
st, b = p("POST", "/v1/vms", {"name": "pbig", "disk_gib": 6})
err = json.loads(b)
assert (st, err["code"]) == (409, "quota_exceeded"), (st, b)
print(f"   ok  disk_gib 6 refused ({st} {err['code']}): {err['error']}")
p("DELETE", "/v1/vms/pbox?force=1")
PY
echo "DISK GROW HVF PASSED"
