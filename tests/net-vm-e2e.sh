#!/bin/bash
# Named-network acceptance test on the M1 (real HVF VMs).
#
# Covers: create/ls/rm, DNS by name+alias, TCP+UDP peers, network isolation,
# peers allowed under --net none (egress still blocked), postgres VM + psql -h db
# from a client VM, 2 forks joining with their own names/IPs, workspace network
# attach, and a throughput + latency measurement between two VMs.
set -uo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
FLINT=${FLINTVM_BIN:-$ROOT/target/release/flintvm}
BASE=${TMPDIR:-/tmp}
TMP=$(mktemp -d "${BASE%/}/flint-net-e2e.XXXXXX")
export FLINTVM_DATA_DIR="$TMP/data" FLINTVM_SOCKET="$TMP/data/flintvmd.sock" FLINTVM_IMAGE_STORE="$TMP/images"
export FLINTVM_KERNEL=${FLINTVM_KERNEL:-$HOME/flint/assets/vmlinux}
export FLINTVM_AGENT=${FLINTVM_AGENT:-$HOME/flint/assets/flint-agent}

cleanup() {
  "$FLINT" daemon stop >/dev/null 2>&1
  pids=$(pgrep -f "flintvm-vmm .*--store $TMP/data/vms" 2>/dev/null || true)
  [ -n "$pids" ] && kill -TERM $pids 2>/dev/null
  sleep 0.3
  pids=$(pgrep -f "flintvm-vmm .*--store $TMP/data/vms" 2>/dev/null || true)
  [ -n "$pids" ] && kill -KILL $pids 2>/dev/null
  rm -rf "$TMP"
}
trap cleanup EXIT INT TERM

PASS=0
FAIL=0
ok() { PASS=$((PASS + 1)); echo "  ok $1"; }
bad() { FAIL=$((FAIL + 1)); echo "  FAIL $1: $2"; }
ck_eq() { if [ "$2" = "$3" ]; then ok "$1 ($3)"; else bad "$1" "got [$2] want [$3]"; fi; }
ck_has() { if echo "$2" | grep -q "$3"; then ok "$1"; else bad "$1" "output [$2]"; fi; }
ck_fail() { if [ "$2" = "0" ]; then bad "$1" "unexpectedly succeeded"; else ok "$1"; fi; }

echo "flint net-vm e2e: data=$FLINTVM_DATA_DIR"

# 1. network lifecycle + DNS + TCP/UDP + isolation --------------------------
echo "== networks, DNS by name/alias, TCP, UDP, isolation"
"$FLINT" network create app >/dev/null || exit 1
"$FLINT" network create other >/dev/null || exit 1
"$FLINT" network ls --json | grep -q '"10.89.1.0/24"' && ok "network create + ls subnet" || bad "network create + ls" "$("$FLINT" network ls)"

"$FLINT" run -d --name db --network app --alias database alpine >/dev/null || exit 1
"$FLINT" run -d --name client --network app alpine >/dev/null || exit 1
"$FLINT" run -d --name outsider --network other alpine >/dev/null || exit 1
"$FLINT" network rm app >/dev/null 2>&1; ck_fail "rm in-use network refused" "$?"

out=$("$FLINT" exec client -- nslookup db 2>&1)
ck_has "DNS by VM name (db -> 10.89.1.2)" "$out" "10.89.1.2"
out=$("$FLINT" exec client -- nslookup database 2>&1)
ck_has "DNS by alias (database)" "$out" "10.89.1.2"
out=$("$FLINT" exec db -- nslookup db 2>&1)
ck_has "self name resolves to 127.0.0.1" "$out" "127.0.0.1"
out=$("$FLINT" exec client -- nslookup outsider 2>&1)
if echo "$out" | grep -q "10.89.2"; then bad "cross-network DNS" "leaked $out"; else ok "other-network name does not resolve"; fi

"$FLINT" exec db -- sh -c '(while true; do printf "HTTP/1.0 200 OK\r\n\r\npong-from-db\n" | nc -l -p 7000; done) >/dev/null 2>&1 & echo started' >/dev/null
"$FLINT" exec db -- sh -c '(while true; do nc -u -l -p 7001 > /tmp/udp-recvd; done) >/dev/null 2>&1 & echo started' >/dev/null
sleep 1
out=$("$FLINT" exec client -- sh -c 'wget -qO- -T 5 http://db:7000' 2>&1)
ck_has "TCP by VM name (HTTP)" "$out" "pong-from-db"
out=$("$FLINT" exec client -- sh -c 'wget -qO- -T 5 http://database:7000' 2>&1)
ck_has "TCP by alias (HTTP)" "$out" "pong-from-db"

"$FLINT" exec client -- sh -c 'printf udp-hello | nc -u -w 1 db 7001' >/dev/null 2>&1
sleep 0.5
out=$("$FLINT" exec db -- cat /tmp/udp-recvd 2>&1)
ck_has "UDP datagram to peer by name" "$out" "udp-hello"

"$FLINT" exec outsider -- sh -c '(while true; do printf "HTTP/1.0 200 OK\r\n\r\npong-other\n" | nc -l -p 7000; done) >/dev/null 2>&1 & echo started' >/dev/null
sleep 1
"$FLINT" exec client -- sh -c 'wget -qO- -T 2 http://10.89.2.2:7000' >/dev/null 2>&1
ck_fail "isolation: client cannot reach other network by raw overlay IP" "$?"
"$FLINT" exec outsider -- sh -c 'wget -qO- -T 2 http://10.89.1.2:7000' >/dev/null 2>&1
ck_fail "isolation: outsider cannot reach app by raw overlay IP" "$?"

# 2. egress policy vs same-network peers -------------------------------------
echo "== --net none (no NIC) and --net none --network (peer-only NIC)"
"$FLINT" run -d --name airgap --net none alpine >/dev/null || exit 1
out=$("$FLINT" exec airgap -- sh -c 'ls /sys/class/net' 2>&1 | tr -d '\r\n ')
ck_eq "plain --net none has only loopback (no eth0)" "$out" "lo"
"$FLINT" rm -f airgap >/dev/null 2>&1
"$FLINT" run -d --name locked --network app --net none alpine >/dev/null || exit 1
out=$("$FLINT" exec locked -- sh -c 'ls /sys/class/net' 2>&1)
ck_has "--net none --network keeps userspace eth0" "$out" "eth0"
out=$("$FLINT" exec locked -- sh -c 'wget -qO- -T 5 http://db:7000' 2>&1)
ck_has "same-network peer allowed under --net none" "$out" "pong-from-db"
"$FLINT" exec locked -- sh -c 'wget -qO- -T 4 http://example.com' >/dev/null 2>&1
ck_fail "internet egress still blocked under --net none" "$?"
"$FLINT" rm -f locked outsider >/dev/null 2>&1

# 3. postgres VM + client psql -h db ----------------------------------------
echo "== postgres VM + psql from client VM"
out=$("$FLINT" exec db -- sh -c 'apk add --no-cache postgresql >/dev/null 2>&1; echo $?' 2>&1)
ck_eq "install postgresql in db" "$(echo "$out" | tail -1)" "0"
out=$("$FLINT" exec client -- sh -c 'apk add --no-cache postgresql-client >/dev/null 2>&1; echo $?' 2>&1)
ck_eq "install postgresql-client in client" "$(echo "$out" | tail -1)" "0"
out=$("$FLINT" exec db -- sh -c '
  set -e
  rm -rf /var/lib/postgresql/data /run/postgresql
  mkdir -p /var/lib/postgresql/data /run/postgresql
  chown -R postgres:postgres /var/lib/postgresql /run/postgresql
  su -s /bin/sh postgres -c "initdb -D /var/lib/postgresql/data --auth=trust >/dev/null"
  echo "host all all 0.0.0.0/0 trust" >> /var/lib/postgresql/data/pg_hba.conf
  su -s /bin/sh postgres -c "pg_ctl -D /var/lib/postgresql/data -l /tmp/pg.log -o \"-c listen_addresses=* -c port=5432\" start >/dev/null"
  echo pg-up
' 2>&1)
ck_has "start postgres in db" "$out" "pg-up"
out=$("$FLINT" exec client -- sh -c 'for i in 1 2 3 4 5 6 7 8 9 10; do pg_isready -h db -U postgres -d postgres >/dev/null 2>&1 && break; sleep 0.5; done; psql -h db -U postgres -d postgres -tAc "select 1"' 2>&1)
ck_has "psql -h db from client (DNS + direct TCP)" "$out" "1"

# 4. two forks join the network with their own names/IPs ---------------------
echo "== two forks joining the network"
"$FLINT" snapshot db --name pgsnap >/dev/null || exit 1
out=$("$FLINT" fork pgsnap -n 2 --name-prefix db- --json 2>&1) || { bad "fork 2" "$out"; exit 1; }
f1=$(echo "$out" | python3 -c 'import json,sys; v=json.load(sys.stdin); print(v[0]["name"])')
f2=$(echo "$out" | python3 -c 'import json,sys; v=json.load(sys.stdin); print(v[1]["name"])')
ip1=$("$FLINT" inspect "$f1" --json | python3 -c 'import json,sys; print(json.load(sys.stdin)["network_ip"])')
ip2=$("$FLINT" inspect "$f2" --json | python3 -c 'import json,sys; print(json.load(sys.stdin)["network_ip"])')
if [ "$ip1" != "$ip2" ] && [ "$ip1" != "10.89.1.2" ] && [ "$ip1" != "10.89.1.3" ]; then
  ok "forks have distinct overlay IPs ($ip1, $ip2)"
else
  bad "fork overlay IPs" "$ip1 $ip2"
fi
out=$("$FLINT" exec client -- nslookup "$f1" 2>&1)
ck_has "client resolves fork $f1" "$out" "$ip1"
out=$("$FLINT" exec "$f1" -- hostname 2>&1)
ck_eq "fork hostname updated" "$out" "$f1"
# Postgres listens on * in the snapshot; each fork should serve on its new IP.
out=$("$FLINT" exec client -- sh -c "for i in 1 2 3 4 5 6 7 8 9 10; do psql -h $f1 -U postgres -d postgres -tAc 'select 1' >/dev/null 2>&1 && psql -h $f2 -U postgres -d postgres -tAc 'select 1' >/dev/null 2>&1 && break; sleep 0.5; done; echo \"\$(( \$(psql -h $f1 -U postgres -d postgres -tAc 'select 1') + \$(psql -h $f2 -U postgres -d postgres -tAc 'select 1') ))\"" 2>&1)
ck_has "client reaches both postgres forks by new name" "$out" "2"
"$FLINT" rm -f "$f1" "$f2" >/dev/null 2>&1

# 5. workspace create/fork with --network ------------------------------------
echo "== workspace --network / fork --network"
"$FLINT" workspace create wsdemo --image alpine --network app --alias wsdb >/dev/null 2>&1
out=$("$FLINT" exec client -- nslookup wsdb 2>&1)
ck_has "workspace joined network (alias wsdb)" "$out" "10.89.1"
"$FLINT" workspace fork wsdemo -n 1 --clone-name wsfork --network app --alias wsforkdb --json >/dev/null 2>&1
out=$("$FLINT" exec client -- nslookup wsforkdb 2>&1)
ck_has "workspace fork joined network (alias wsforkdb)" "$out" "10.89.1"
"$FLINT" rm -f wsdemo wsfork >/dev/null 2>&1

# 6. throughput + latency between two VMs ------------------------------------
echo "== throughput + latency between two VMs"
# Raw TCP probe (static musl). Conditions: 2 vCPU / 512 MiB Alpine VMs on
# network app, release flintvm-vmm, direct VMM-to-VMM unix-socket path, 128 KiB
# smoltcp TCP buffers, 1 MiB host unix-stream socket buffers, 64 MiB one-way
# transfers and 2000 single-byte round trips on a loopback-like guest pair.
if rustc --target aarch64-unknown-linux-musl -C linker=rust-lld \
    -C link-self-contained=yes -C target-feature=+crt-static \
    "$ROOT/bench/netprobe.rs" -o "$TMP/netprobe" >/dev/null 2>&1; then
  "$FLINT" cp "$TMP/netprobe" db:/tmp/np >/dev/null 2>&1
  "$FLINT" cp "$TMP/netprobe" client:/tmp/np >/dev/null 2>&1
  "$FLINT" exec db -- sh -c '/tmp/np echo 9100 >/dev/null 2>&1 & /tmp/np serve 9101 >/dev/null 2>&1 & sleep 0.3; echo up' >/dev/null
  for i in 1 2 3; do
    lout=$("$FLINT" exec client -- /tmp/np lat db 9100 2000 2>&1 | tail -1)
    tout=$("$FLINT" exec client -- /tmp/np tput db 9101 67108864 2>&1 | tail -1)
    echo "  run $i: latency $lout; throughput $tout"
  done
else
  echo "  (rustc musl target unavailable; using busybox dd|nc fallback)"
  for i in 1 2 3; do
    "$FLINT" exec db -- sh -c '(nc -l -p 9000 > /dev/null) >/dev/null 2>&1 & echo up' >/dev/null
    sleep 0.3
    tout=$("$FLINT" exec client -- sh -c '
      s=$(awk "{print \$1}" /proc/uptime)
      dd if=/dev/zero bs=1048576 count=32 2>/dev/null | nc -w 20 db 9000
      e=$(awk "{print \$1}" /proc/uptime)
      awk -v s="$s" -v e="$e" "BEGIN{d=e-s; if (d<=0) d=0.001; printf \"%.1f MiB/s (%.3fs)\\n\", 32/d, d}"
    ' 2>&1 | tail -1)
    echo "  run $i: throughput $tout"
  done
fi

# psql round-trip latency (single connection, 100 trivial queries).
out=$("$FLINT" exec client -- sh -c '
  { echo "\\timing on"; i=0; while [ $i -lt 100 ]; do echo "select 1;"; i=$((i+1)); done; } > /tmp/q.sql
  psql -h db -U postgres -d postgres -q -f /tmp/q.sql 2>/dev/null | awk "/Time:/{gsub(\"ms\",\"\",\$2); print \$2}" | sort -n | awk "{a[NR]=\$1} END{if(NR) printf \"median %.3f ms, min %.3f ms over %d queries\\n\", a[int((NR+1)/2)], a[1], NR}"
' 2>&1 | tail -1)
echo "  psql latency: $out"

# 7. rm network after cleanup ------------------------------------------------
"$FLINT" rm -f db client >/dev/null 2>&1
"$FLINT" network rm app >/dev/null 2>&1
ck_eq "network rm after VMs removed" "$?" "0"
"$FLINT" network rm other >/dev/null 2>&1
ck_eq "network rm other" "$?" "0"

echo "PASS=$PASS FAIL=$FAIL"
[ "$FAIL" = "0" ]
