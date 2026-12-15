#!/bin/bash
# flint networking smoke test (run ON the Mac). Builds a throwaway Alpine rootfs
# whose init configures eth0 by hand, then boots it with the VMM's built-in
# userspace network stack and exercises DNS, HTTP(S), latency, throughput and a
# host->guest port forward. Everything runs as the normal user: no sudo, no
# socket_vmnet, no helper daemons.
#
#   tools/net-smoke.sh
#
# Environment: ROOT (repo copy on the Mac, default ~/flint/work/net),
# ASSETS (~/flint/assets), HTTP_PORT (18000), FWD_PORT (18080), MEM_MIB (512).
set -euo pipefail

ROOT=${ROOT:-$HOME/flint/work/net}
ASSETS=${ASSETS:-$HOME/flint/assets}
HTTP_PORT=${HTTP_PORT:-18000}
FWD_PORT=${FWD_PORT:-18080}
MEM_MIB=${MEM_MIB:-512}
EXTRA=${EXTRA:-}          # extra VMM flags, e.g. --no-sandbox for diagnosis
RESTORE=${RESTORE:-0}     # 1: also test snapshot -> restore -> networking
CONFIG=${CONFIG:-0}       # 1: boot through --config <vm.json> instead of flags
DHCP=${DHCP:-1}           # 0: static-only guest + --no-net-dhcp
RUST_LOG=${RUST_LOG:-flint_vmm=info}
MKE2FS=/opt/homebrew/opt/e2fsprogs/sbin/mke2fs
VM=$ROOT/target/release/flintvm-vmm
KERNEL=${KERNEL:-$ASSETS/vmlinux-flint}
[ -f "$KERNEL" ] || KERNEL=$ASSETS/vmlinux
WORK=$(mktemp -d /tmp/flint-net-smoke.XXXXXX)
HTTP_PID=""
VM_PID=""
cleanup() {
  [ -n "$HTTP_PID" ] && kill "$HTTP_PID" 2>/dev/null || true
  [ -n "$VM_PID" ] && kill "$VM_PID" 2>/dev/null || true
  rm -rf "$WORK"
}
trap cleanup EXIT

[ -x "$VM" ] || { echo "missing $VM: build it first (cargo build --release -p flint-vmm-bin)"; exit 1; }
[ -x "$MKE2FS" ] || { echo "missing $MKE2FS"; exit 1; }

echo "== assets =="
ls -l "$KERNEL" "$ASSETS/alpine.tgz"

# --- host file server: a tiny file for latency, 50 MiB for throughput ----------
mkdir -p "$WORK/www"
echo "tiny" > "$WORK/www/tiny.txt"
dd if=/dev/urandom of="$WORK/www/blob.bin" bs=1m count=50 2>/dev/null
python3 -m http.server "$HTTP_PORT" --bind 127.0.0.1 --directory "$WORK/www" \
  >"$WORK/http.log" 2>&1 &
HTTP_PID=$!
sleep 0.5
echo "== host server: $(curl -s -o /dev/null -w '%{http_code}' http://127.0.0.1:$HTTP_PORT/tiny.txt) on :$HTTP_PORT =="

# --- rootfs -------------------------------------------------------------------
mkdir -p "$WORK/rootfs"
tar -xzf "$ASSETS/alpine.tgz" -C "$WORK/rootfs" 2>/dev/null || true
mkdir -p "$WORK/rootfs"/{proc,sys,tmp,run,www,etc}
cat > "$WORK/rootfs/sbin/flint-init" <<'INIT'
#!/bin/sh
export PATH=/sbin:/bin:/usr/sbin:/usr/bin
mount -t proc proc /proc 2>/dev/null
mount -t sysfs sys /sys 2>/dev/null
mount -t devtmpfs dev /dev 2>/dev/null
mount -t tmpfs tmp /tmp 2>/dev/null
hostname flint-net
echo "=== flint-net guest ==="
echo "kernel: $(uname -r)"

ip link set eth0 up 2>/dev/null
# The kernel's netwatch polls carrier once a second; wait for the link.
i=0
while [ $i -lt 40 ]; do
  ip link show eth0 2>/dev/null | grep -q "state UP" && break
  sleep 0.2
  i=$((i + 1))
done
echo "--- after carrier wait: $(ip link show eth0 | head -1)"

if [ "__DHCP__" = 1 ]; then
  echo "--- DHCP (stock-image path: busybox udhcpc)"
  timeout 25 udhcpc -i eth0 -q -n -t 5 -T 3 2>&1 | tail -6
else
  echo "--- DHCP disabled (static cmdline path only)"
fi
echo "DHCP_ADDR=$(ip -4 addr show eth0 | awk '/inet /{print $2}')"
echo "DHCP_ROUTE=$(ip route | head -1)"

# static eth0 from the cmdline values (what flint-agent does in real images)
if ip link set eth0 up 2>/dev/null; then
  ip addr add 10.0.2.15/24 dev eth0 2>/dev/null
  ip route add default via 10.0.2.2 2>/dev/null
  HAVE_IP=1
else
  ifconfig eth0 10.0.2.15 netmask 255.255.255.0 up
  route add default gw 10.0.2.2
  HAVE_IP=
fi
echo "nameserver 10.0.2.3" > /etc/resolv.conf
echo "--- eth0"
if [ -n "$HAVE_IP" ]; then ip addr show eth0; ip route; else ifconfig eth0; route -n; fi

echo "--- ping gateway"
ping -c 1 -W 2 10.0.2.2 || echo "PING GW FAILED"
echo "--- ping 8.8.8.8 (synthetic reply)"
ping -c 1 -W 2 8.8.8.8 || echo "PING 8.8.8.8 FAILED"

echo "--- DNS nslookup example.com"
nslookup example.com || echo "DNS FAILED"

echo "--- HTTP example.com"
wget -O - http://example.com > /tmp/http.html
echo "HTTP_RC=$? BYTES=$(wc -c < /tmp/http.html)"
head -c 120 /tmp/http.html; echo
echo "--- HTTPS example.com"
wget -O /tmp/https.html https://example.com
echo "HTTPS_RC=$? BYTES=$(wc -c < /tmp/https.html)"
head -c 120 /tmp/https.html; echo

now_ms() { awk '{printf "%d", $1 * 1000}' /proc/uptime; }
echo "--- single tiny GET via the gateway"
wget -O /dev/null "http://10.0.2.2:__HTTP_PORT__/tiny.txt"
echo "TINY_GET_RC=$?"
echo "--- latency: 100 sequential tiny GETs via the gateway"
t0=$(now_ms)
for i in $(seq 100); do wget -qO /dev/null "http://10.0.2.2:__HTTP_PORT__/tiny.txt" || echo "tiny get $i failed"; done
t1=$(now_ms)
echo "LATENCY_MS_TOTAL=$((t1 - t0)) N=100"

echo "--- throughput: 50 MiB from the host via 10.0.2.2"
t0=$(now_ms)
wget -qO /dev/null "http://10.0.2.2:__HTTP_PORT__/blob.bin" || echo "DOWNLOAD FAILED"
t1=$(now_ms)
ms=$((t1 - t0))
[ "$ms" -lt 1 ] && ms=1
echo "THROUGHPUT_KBPS=$(( 51200 * 1000 / ms )) (50 MiB in ${ms} ms)"

# --- port forward: guest httpd on 8080, host curls 127.0.0.1:FWD_PORT ----------
# no busybox httpd in Alpine; answer one request at a time with nc
mkdir -p /www
# BusyBox nc in Alpine has no -e/-q: serve one canned response per connection.
while true; do
  { printf 'HTTP/1.0 200 OK\r\nContent-Type: text/plain\r\n\r\nhello from the guest\n'; } \
    | nc -l -p 8080 -w 2 2>/dev/null
done &
sleep 1
echo "--- listeners:"; netstat -ltn 2>&1 | head -8
echo "PORTFORWARD_READY"
i=0
while [ $i -lt 40 ]; do sleep 1; i=$((i + 1)); done
# Phase 2 runs after a possible snapshot/restore, which resumes inside the wait.
echo "PHASE2_START"
echo "--- arp table after restore:"; cat /proc/net/arp
echo "--- resolv.conf: $(cat /etc/resolv.conf | tr '\n' ' ')"
nslookup example.com 2>&1 | tail -6
nslookup example.com >/dev/null 2>&1 && echo "PHASE2_DNS_OK" || echo "PHASE2_DNS_FAIL"
wget -qO /dev/null "http://10.0.2.2:__HTTP_PORT__/tiny.txt" && echo "PHASE2_HTTP_OK" || echo "PHASE2_HTTP_FAIL"
nslookup example.com 2>&1 | grep -q "Name:.*example.com" && echo "PHASE2_RESOLVES" || true
echo "=== flint-net guest done ==="
sync
poweroff -f
INIT
for sed_i in "-i ''" "-i"; do
  # shellcheck disable=SC2086
  sed $sed_i -e "s/__HTTP_PORT__/$HTTP_PORT/g" -e "s/__DHCP__/$DHCP/g" \
    "$WORK/rootfs/sbin/flint-init" 2>/dev/null && break
done
chmod +x "$WORK/rootfs/sbin/flint-init"
"$MKE2FS" -q -t ext4 -b 4096 -d "$WORK/rootfs" "$WORK/rootfs.ext4" 256M
echo "== rootfs: $(du -h "$WORK/rootfs.ext4" | cut -f1) =="

# --- boot --------------------------------------------------------------------
# Sign fresh: HVF needs the entitlement, and the build overwrites the binary.
codesign -s - -f --entitlements "$ROOT/flint.entitlements" "$VM"
LOG1=$WORK/console.log
LOG=$LOG1
if [ "$CONFIG" = 1 ]; then
  cat > "$WORK/vm.json" <<JSON
{"kernel":"$ASSETS/vmlinux","rootfs":"$WORK/rootfs.ext4","cmdline":"init=/sbin/flint-init",
 "vcpus":2,"mem_mib":$MEM_MIB,"store":"$WORK/vmstore","control":"$WORK/ctl.sock",
 "net":true,"net_ports":["$FWD_PORT:8080"]}
JSON
  RUST_LOG="$RUST_LOG" "$VM" --config "$WORK/vm.json" $EXTRA >"$LOG" 2>&1 &
else
  RUST_LOG="$RUST_LOG" "$VM" --net --port "$FWD_PORT:8080" --smp 2 --mem "$MEM_MIB" \
      --store "$WORK/vmstore" --control-sock "$WORK/ctl.sock" \
      --append "init=/sbin/flint-init" $EXTRA \
      "$KERNEL" "$WORK/rootfs.ext4" >"$LOG" 2>&1 &
fi
VM_PID=$!

# Wait for the guest to be ready, then prove the forward from the host.
for i in $(seq 1 300); do
  if grep -q PORTFORWARD_READY "$LOG" 2>/dev/null; then break; fi
  if ! kill -0 "$VM_PID" 2>/dev/null; then break; fi
  sleep 0.2
done
echo "--- host -> guest port forward (127.0.0.1:$FWD_PORT -> guest:8080)"
FORWARD_OK=""
for i in $(seq 1 20); do
  if body=$(curl -s --max-time 2 "http://127.0.0.1:$FWD_PORT/hello.txt") && [ -n "$body" ]; then
    echo "$body"
    FORWARD_OK=1
    break
  fi
  sleep 0.5
done
[ -n "$FORWARD_OK" ] && echo "PORTFORWARD_OK" || echo "PORTFORWARD_FAILED"

if [ "$RESTORE" = 1 ]; then
  echo "--- snapshot -> restore -> networking"
  printf '{"action":"snapshot","name":"net1"}\n' | nc -U "$WORK/ctl.sock" -w 3
  sleep 0.5
  ls "$WORK/vmstore/snapshots" 2>/dev/null || echo "no snapshot dir"
  kill "$VM_PID" 2>/dev/null || true
  wait "$VM_PID" 2>/dev/null || true
  VM_PID=""
  LOG=$WORK/console-restored.log
  "$VM" --restore net1 --store "$WORK/vmstore" --net --port "$FWD_PORT:8080" \
        --smp 2 --mem "$MEM_MIB" $EXTRA "$KERNEL" "$WORK/rootfs.ext4" \
        >"$LOG" 2>&1 &
  VM_PID=$!
  for i in $(seq 1 600); do
    grep -q "PHASE2_" "$LOG" 2>/dev/null && break
    kill -0 "$VM_PID" 2>/dev/null || break
    sleep 0.2
  done
  grep -E "PHASE2_" "$LOG" || echo "PHASE2_MISSING"
  echo "--- restored-guest forward check"
  curl -s --max-time 5 "http://127.0.0.1:$FWD_PORT/hello.txt" || echo "restored forward failed"
  echo
fi

# Watchdog: the guest should power itself off; do not hang the harness.
deadline=$((SECONDS + 150))
while kill -0 "$VM_PID" 2>/dev/null && [ "$SECONDS" -lt "$deadline" ]; do sleep 1; done
if kill -0 "$VM_PID" 2>/dev/null; then
  echo "VM did not exit; killing it"
  kill "$VM_PID" 2>/dev/null || true
fi
wait "$VM_PID" 2>/dev/null || true
VM_PID=""
echo "================ boot log head ================"
head -12 "$LOG1"
echo "================ boot guest console ================"
cat "$LOG1"
if [ "$LOG" != "$LOG1" ]; then
  echo "================ restored guest console ================"
  cat "$LOG"
fi
echo "================ end ================"
