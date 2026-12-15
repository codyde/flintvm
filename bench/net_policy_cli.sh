#!/bin/sh
# CLI-level acceptance for per-VM egress policy: flintvm run --net, net policy,
# net log, live changes, and the net.denied event stream.
set -u
REPO="$HOME/flint/work/net"
ASSETS="$HOME/flint/assets"
ROOTFS="$HOME/flint/work/bench/rootfs/alpine-agent.ext4"
export FLINTVM_DATA_DIR=/tmp/flint-netcli
export FLINTVM_KERNEL="$ASSETS/vmlinux-flint"
export FLINTVM_INIT=/sbin/flint-agent
export PATH="$REPO/target/release:$PATH"
rm -rf "$FLINTVM_DATA_DIR"
F=flint
fail=0

ck() { # name expected actual
  if [ "$3" = "$2" ]; then echo "PASS  $1"; else echo "FAIL  $1 (want $2, got $3)"; fail=1; fi
}
ckc() { # name pattern text
  case "$3" in *"$2"*) echo "PASS  $1" ;; *) echo "FAIL  $1 (want ~$2, got: $3)"; fail=1;; esac
}

$F daemon start >/tmp/cli-daemon.log 2>&1 || { echo "FAIL  daemon start"; cat /tmp/cli-daemon.log; exit 1; }
$F images import nettest "$ROOTFS" >/tmp/cli-import.log 2>&1 || { echo "FAIL  images import"; tail -3 /tmp/cli-import.log; exit 1; }

$F run -d --name pol --net allow:10.0.2.2/32,example.com nettest >/tmp/cli-run.log 2>&1
ckc "run -d with an allow policy" "pol" "$(cat /tmp/cli-run.log)"

ckc "net policy shows mode" '"mode": "allow"' "$($F net policy pol --json)"
ckc "net policy shows summary" "allow (1 domains, 1 cidrs)" "$($F net policy pol --json)"

out=$($F exec pol -- wget -qO- https://example.com 2>&1 | head -c 40)
ckc "allowed domain fetches over TLS" "html" "$out"

n=$($F exec pol -- sh -c 'nslookup pypi.org 2>&1' | grep -c REFUSED)
ck "disallowed name refused in-band" "1" "$([ "$n" -ge 1 ] && echo 1 || echo 0)"
out=$($F exec pol -- sh -c 'nc -w 2 1.1.1.1 443 </dev/null >/dev/null 2>&1; echo rc=$?')
ck "raw resolver IP refused" "rc=1" "$out"

log=$($F net log pol --limit 50)
ckc "net log renders a table" "DESTINATION" "$log"
ckc "net log names the denied domain" "pypi.org" "$log"
ckc "net log shows the denial reason" "known DNS/DoH resolver" "$log"

# Live change: switch to none, then back to the dev preset.
$F net policy pol none >/tmp/cli-pol1.log 2>&1
ckc "net policy none applied" "none" "$(cat /tmp/cli-pol1.log)"
out=$($F exec pol -- sh -c 'wget -T 2 -qO- https://example.com >/dev/null 2>&1; echo rc=$?')
ck "egress blocked after live change" "rc=1" "$out"

# net.denied events: stream events in the background, cause a denial, look for it.
( timeout 6 $F events > /tmp/cli-events.log 2>&1 ) &
sleep 1
$F exec pol -- sh -c 'nc -w 2 192.168.55.1 80 </dev/null >/dev/null 2>&1; true' >/dev/null 2>&1
wait
ckc "net.denied event on the stream" "net.denied" "$(cat /tmp/cli-events.log)"

$F net policy pol dev >/tmp/cli-pol2.log 2>&1
ckc "dev preset applies live" "domains" "$(cat /tmp/cli-pol2.log)"
n=$($F exec pol -- sh -c 'nslookup pypi.org 2>&1' | grep -c "Address:")
ck "dev preset allows pypi.org DNS" "1" "$([ "$n" -ge 1 ] && echo 1 || echo 0)"

# JSON policy over the CLI.
$F net policy pol '{"mode":"allow","allow":{"cidrs":["10.0.2.2/32"]}}' --json >/tmp/cli-pol3.log 2>&1
ckc "JSON policy accepted" '"mode": "allow"' "$(cat /tmp/cli-pol3.log)"

# Workspaces share the same --net grammar (the CLI lane's workspace create).
$F workspace create wsnet --image nettest --net dev >/tmp/cli-ws.log 2>&1
ckc "workspace create --net dev" "wsnet" "$(cat /tmp/cli-ws.log)"
n=$($F workspace exec wsnet -- sh -c 'nslookup pypi.org 2>&1' | grep -c "Address:")
ck "workspace dev allows pypi.org DNS" "1" "$([ "$n" -ge 1 ] && echo 1 || echo 0)"
m=$($F workspace inspect wsnet --json | grep -c '"net": "dev"')
ck "workspace records the policy" "1" "$([ "$m" -ge 1 ] && echo 1 || echo 0)"
out=$($F workspace create wsbad --image nettest --net bogus 2>&1 | head -1)
ckc "workspace rejects an unknown policy" "unknown network mode" "$out"
$F workspace rm wsnet >/dev/null 2>&1

$F rm -f pol >/dev/null 2>&1
$F daemon stop >/dev/null 2>&1
rm -rf "$FLINTVM_DATA_DIR"

[ $fail -eq 0 ] && echo "CLI policy acceptance: all checks passed" || echo "CLI policy acceptance: FAILURES"
exit $fail
