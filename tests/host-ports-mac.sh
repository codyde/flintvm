#!/usr/bin/env bash
# Plugin-declared host ports on real HVF, in an isolated flintvmd (temp data
# dir and image store; the kernel is read from ~/.flintvm): a plugin granted
# host_ports = [OPEN] with dev egress reaches a listener on the Mac's
# 127.0.0.1:OPEN as 10.0.2.2:OPEN, and is refused on 127.0.0.1:CLOSED. Local
# VMs are unchanged (full reaches both, dev neither).
#
#   cargo build -p flint -p flintd -p flint-vmm-bin
#   codesign -s - -f --entitlements flint.entitlements target/debug/flintvm-vmm
#   tests/host-ports-mac.sh
set -euo pipefail
FLINT="${FLINT_DIR:-$(cd "$(dirname "$0")/.." && pwd)}"
FV="$FLINT/target/debug/flintvm"
FVD="$FLINT/target/debug/flintvmd"
VMM="$FLINT/target/debug/flintvm-vmm"
LOAD=$(sysctl -n vm.loadavg | awk '{print int($2)}')
[ "$LOAD" -le 40 ] || { echo "load $LOAD is above 40: backing off"; exit 75; }
W=$(mktemp -d /tmp/flintvm-hostports.XXXXXX)
PID="" SRV=()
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
  [ ${#SRV[@]} -gt 0 ] && kill "${SRV[@]}" 2>/dev/null
  rm -rf "$W"
  exit $rc
}
trap cleanup EXIT
export FLINTVM_DATA_DIR="$W/data" FLINTVM_SOCKET="$W/data/flintvmd.sock" FLINTVM_IMAGE_STORE="$W/images" \
  FLINTVM_RUN_DIR="$W/run" FLINTVM_VMM="$VMM" NO_COLOR=1
mkdir -p "$W/data" "$W/www"
api() { curl -sS --max-time 120 --unix-socket "$FLINTVM_SOCKET" -X "$1" "http://flintvmd$2"; }
free_port() { python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1])'; }
# From inside a VM: does 10.0.2.2:PORT answer?
PROBE='wget -qO- -T 3 http://10.0.2.2:$0/ 2>/dev/null | grep -q gateway-ok && echo REACHED || echo REFUSED'
probe() { "$FV" exec "$1" -- sh -c "$PROBE" "$2"; }

echo "== two listeners on the Mac's loopback"
echo gateway-ok >"$W/www/index.html"
OPEN=$(free_port)
CLOSED=$(free_port)
for p in "$OPEN" "$CLOSED"; do
  python3 -m http.server --bind 127.0.0.1 --directory "$W/www" "$p" >/dev/null 2>&1 &
  SRV+=($!)
done
for p in "$OPEN" "$CLOSED"; do
  for _ in $(seq 1 50); do curl -s "http://127.0.0.1:$p/" >/dev/null && break; sleep 0.1; done
done
ok "127.0.0.1:$OPEN (declared) and 127.0.0.1:$CLOSED (not declared)"

echo "== isolated flintvmd, alpine"
"$FVD" serve --socket "$FLINTVM_SOCKET" >"$W/flintvmd.log" 2>&1 &
PID=$!
for _ in $(seq 1 50); do api GET /v1/info >/dev/null 2>&1 && break; sleep 0.2; done
"$FV" pull alpine:3.21 >/dev/null 2>&1

echo "== a plugin box: dev egress + host_ports = [$OPEN]"
ROOTFS=$(api GET /v1/images | python3 -c 'import json,sys; print([x for x in json.load(sys.stdin)["images"] if "alpine" in x["reference"]][0]["rootfs"])')
cp -c "$ROOTFS" "$W/runner.ext4"
SHA=$(shasum -a 256 "$W/runner.ext4" | cut -d' ' -f1)
python3 - "$FLINTVM_SOCKET" "$W/runner.ext4" "$SHA" "$OPEN" "$CLOSED" "$PROBE" <<'PY'
import base64, json, socket, sys
main, path, sha, open_p, closed_p, probe = sys.argv[1:]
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
          "max_cpus_per_vm": 2, "max_total_mem_mib": 2048, "images": {"runner": sha}, "egress": ["dev"],
          "default_image": "runner", "default_egress": "dev", "host_ports": [int(open_p)]}
st, b = main_api("POST", "/v1/plugins/sessions", {"installation": INST, "plugin": "p", "release": 1, "service": "s", "grants": grants})
assert st == 201, b
sess = json.loads(b)
def p(m, u, body=None):
    s = socket.socket(socket.AF_UNIX); s.connect(sess["socket"])
    s.sendall(f"FLINTVM-CAP {sess['token']}\n".encode())
    line = b""
    while not line.endswith(b"\n"): line += s.recv(1)
    return http(s, m, u, body)
st, b = p("POST", "/v1/vms", {"name": "pbox", "mem_mib": 512})
assert st == 201, b
vm = json.loads(b)
print(f"   ok  plugin box net policy: {vm['net']}")
assert vm["net"] == f"dev,host:{open_p}", vm["net"]
def run(port):
    st, b = p("POST", "/v1/vms/pbox/exec", {"argv": ["sh", "-c", probe, port]})
    assert st == 200, b
    return "".join(base64.b64decode(json.loads(l)["data"]).decode() for l in b.decode().splitlines() if '"data"' in l).strip()
got = run(open_p)
assert got == "REACHED", got
print(f"   ok  10.0.2.2:{open_p} (declared): {got}")
got = run(closed_p)
assert got == "REFUSED", got
print(f"   ok  10.0.2.2:{closed_p} (undeclared): {got}")
p("DELETE", "/v1/vms/pbox?force=1")
PY

echo "== local VMs are unchanged"
"$FV" run -d -n lfull --net full alpine:3.21 >/dev/null
"$FV" run -d -n ldev --net dev alpine:3.21 >/dev/null
[ "$(probe lfull "$OPEN")/$(probe lfull "$CLOSED")" = "REACHED/REACHED" ] || die "--net full lost the host"
ok "--net full reaches both, as before"
[ "$(probe ldev "$OPEN")/$(probe ldev "$CLOSED")" = "REFUSED/REFUSED" ] || die "--net dev reached the host"
ok "--net dev reaches neither, as before"
echo "HOST PORTS HVF PASSED"
