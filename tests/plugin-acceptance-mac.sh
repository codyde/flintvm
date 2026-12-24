#!/usr/bin/env bash
# Plugin acceptance test on a real Mac (milestone 4 exit test: "fresh Mac
# acceptance test, failed apply rolls back, restart survives login, offline
# removal works"). The full stack, nothing faked on flintvm's side: real
# launchd, the launcher, the restricted listener, real HVF VMs, and the real
# hatchway programs (hatchway-host, vmd-flint --plugin-api 1, vmlink,
# rungate-configd) against hatchway-host-mockhub, never the live hub.
#
#   HATCHWAY_DIR=~/src/rungate tests/plugin-acceptance-mac.sh
#
# Needs, built beforehand (the script builds nothing it can't throw away):
#   flintvm (this checkout)  cargo build -p flint --features plugin-test-hooks
#                            cargo build -p flintd -p flint-vmm-bin
#                            cargo build -p flintvm-plugin --features fixtures --example serve --example sign
#                            codesign -s - -f --entitlements flint.entitlements target/debug/flintvm-vmm
#                            crates/flint-agent/scripts/build-agent.sh
#   hatchway (HATCHWAY_DIR)  cargo build -p hatchway-host -p vmd-flint -p vmlink -p rungate-configd
#                            vm-agent for aarch64-unknown-linux-musl (crates/vm-agent)
#                            hatchway-host-mockhub with --link and --state
#   e2fsprogs (E2FSPROGS)    e2fsck + resize2fs, to shrink the runner image (Homebrew's)
#
# What it touches, and puts back: the plugin `hatchway-acceptance` (its
# LaunchAgents org.flintvm.plugin.hatchway-acceptance.*, the reconcile agent
# if no other plugin needs it, Keychain items hatchway-acceptance/…), and
# ~/.flintvm: the running flintvmd on ~/.flintvm/flintvmd.sock (only if it has
# no VMs) is replaced by this checkout's for the run, ~/.flintvm/state.db is
# backed up first and restored after, and the user's daemon is restarted. It
# never touches com.hatchway.host-* or ~/Library/Application Support/hatchway-host.
# Backs off (exit 75) when the 1-minute load is above 40.
#
# Prints one `RESULT key=value` line per measurement; ACCEPTANCE_RESULTS=FILE
# also writes them as JSON.
set -euo pipefail

NAME=hatchway-acceptance
HOST_NAME=acceptance
LABEL="alice-$HOST_NAME"
FLINT="${FLINT_DIR:-$(cd "$(dirname "$0")/.." && pwd)}"
HW="${HATCHWAY_DIR:?set HATCHWAY_DIR to a built rungate checkout}"
E2="${E2FSPROGS:-/opt/homebrew/opt/e2fsprogs/sbin}"
FV="$FLINT/target/debug/flintvm"
FVD="$FLINT/target/debug/flintvmd"
VMM="$FLINT/target/debug/flintvm-vmm"
AGENT="${FLINT_AGENT:-$FLINT/dist/flint-agent-aarch64}"
SERVE="$FLINT/target/debug/examples/serve"
SIGN="$FLINT/target/debug/examples/sign"
HB="$HW/target/debug"
VMAGENT="$HW/crates/vm-agent/target/aarch64-unknown-linux-musl/release/vm-agent"
TEMPLATE="$HW/packaging/flintvm-plugin/plugin.toml.in"
CACHE="$FLINT/target/acceptance-cache"
DATA="$HOME/.flintvm"
SOCK="$DATA/flintvmd.sock"
DOMAIN="gui/$(id -u)"
RECONCILE=org.flintvm.plugins.reconcile

T0=$(date +%s)
log() { printf '\n== [%4ss] %s\n' "$(($(date +%s) - T0))" "$*"; }
ok() { printf '   ok  %s\n' "$*"; }
die() {
  printf '   FAIL %s\n' "$*" >&2
  exit 1
}
now_ms() { python3 -c 'import time; print(int(time.time()*1000))'; }
secs() { python3 -c "print(f'{($2 - $1) / 1000:.2f}')"; }
RESULTS=()
result() {
  RESULTS+=("$1=$2")
  echo "RESULT $1=$2"
}
# jget FILE|- EXPR: evaluate a Python expression over the JSON as `j`.
jget() { python3 -c 'import json,sys; j=json.load(open(sys.argv[1]) if sys.argv[1]!="-" else sys.stdin); v=eval(sys.argv[2]); print(v if not isinstance(v,(dict,list)) else json.dumps(v))' "$@"; }
free_port() { python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1])'; }
api() { curl -sS --max-time 60 --unix-socket "$SOCK" -X "$1" "http://flintvmd$2" ${3:+-H 'Content-Type: application/json' -d "$3"}; }
hub() { curl -sS --max-time 330 -X POST "http://127.0.0.1:$HUBP$1" -H 'Content-Type: application/json' -H 'Expect:' -d "$2"; }
until_ok() { # until_ok SECS WHAT CMD...: retry CMD until it succeeds
  local limit=$1 what=$2 end
  shift 2
  end=$(($(date +%s) + limit))
  until "$@" >/dev/null 2>&1; do
    if [ "$(date +%s)" -ge "$end" ]; then
      [ -n "${ON_TIMEOUT:-}" ] && "$ON_TIMEOUT"
      die "timed out after ${limit}s waiting for $what"
    fi
    sleep 1
  done
}
hb_jobs() { launchctl list | grep -c 'com\.hatchway\.host' || true; }
our_jobs() { launchctl list | grep -cE "org\.flintvm\.plugin\.$NAME\." || true; }
our_plists() {
  local n=0 p
  for p in "$HOME/Library/LaunchAgents/org.flintvm.plugin.$NAME."*.plist; do [ -e "$p" ] && n=$((n + 1)); done
  echo "$n"
}
installed_plugins() { # plugin directories (not dotfiles)
  local n=0 d
  for d in "$DATA/plugins"/*/; do [ -d "$d" ] && n=$((n + 1)); done
  echo "$n"
}
keychain_items() { security dump-keychain 2>/dev/null | grep -c "\"acct\"<blob>=\"$NAME/" || true; }

# --- preflight ---------------------------------------------------------------
[ "$(uname -s)/$(uname -m)" = Darwin/arm64 ] || die "needs an Apple-silicon Mac"
LOAD=$(sysctl -n vm.loadavg | awk '{print int($2)}')
if [ "$LOAD" -gt 40 ]; then
  echo "load average $LOAD is above 40: backing off"
  exit 75
fi
for f in "$FV" "$FVD" "$VMM" "$AGENT" "$SERVE" "$SIGN" "$HB/hatchway-host" "$HB/hatchway-host-mockhub" \
  "$HB/vmd-flint" "$HB/vmlink" "$HB/rungate-configd" "$VMAGENT" "$TEMPLATE" "$E2/e2fsck" "$E2/resize2fs"; do
  [ -e "$f" ] || die "missing $f (see the header for how to build it)"
done
"$HB/hatchway-host-mockhub" --help 2>&1 | grep -q -- '--link' || die "hatchway-host-mockhub has no --link (needs the mock runner link)"
launchctl print "$DOMAIN/org.flintvm.daemon" >/dev/null 2>&1 && die "flintvmd runs under launchd here; stop it first (flintvm daemon uninstall)"
WORK=$(mktemp -d /tmp/flintvm-acc.XXXXXX)
HB_JOBS_BEFORE=$(hb_jobs)
USER_DAEMON=$(ps -axo command= | grep -E "flintvmd serve --socket $SOCK\$" | grep -v grep | head -1 || true)
USER_DAEMON_PID=$(pgrep -f "flintvmd serve --socket $SOCK\$" | head -1 || true)
DAEMON_PID=""
HUB_PID=""
SERVE_PID=""
INST=""

stop_hub() {
  if [ -n "$HUB_PID" ]; then
    kill "$HUB_PID" 2>/dev/null || true
    wait "$HUB_PID" 2>/dev/null || true
  fi
  exec 7>&- 2>/dev/null || true
  HUB_PID=""
}

start_hub() {
  rm -f "$WORK/hub.in" && mkfifo "$WORK/hub.in"
  "$HB/hatchway-host-mockhub" --listen "127.0.0.1:$HUBP" --link "127.0.0.1:$LINKP" \
    --state "$WORK/hub-state.json" --pending-polls 1 <"$WORK/hub.in" >"$WORK/hub.out" 2>>"$WORK/hub.err" &
  HUB_PID=$!
  exec 7>"$WORK/hub.in"
  until_ok 20 "the mock hub" curl -sf "http://127.0.0.1:$HUBP/api/mock/state"
}

start_daemon() {
  FLINTVM_VMM="$VMM" FLINTVM_AGENT="$AGENT" nohup "$FVD" serve --socket "$SOCK" >>"$WORK/flintvmd.log" 2>&1 &
  DAEMON_PID=$!
  until_ok 30 "flintvmd" api GET /v1/info
}

stop_daemon() {
  [ -n "$DAEMON_PID" ] || return 0
  api POST /v1/shutdown >/dev/null 2>&1 || kill "$DAEMON_PID" 2>/dev/null || true
  for _ in $(seq 1 100); do kill -0 "$DAEMON_PID" 2>/dev/null || break; sleep 0.2; done
  kill -9 "$DAEMON_PID" 2>/dev/null || true
  DAEMON_PID=""
}

cleanup() {
  local rc=$?
  set +e
  log "cleanup"
  export FLINTVM_NO_BROWSER=1
  if [ -d "$DATA/plugins/$NAME" ]; then
    "$FV" plugin rm "$NAME" --purge --yes >/dev/null 2>&1
  fi
  "$FV" plugin rm "$NAME" --abandon-revoke >/dev/null 2>&1
  for p in "$HOME/Library/LaunchAgents/org.flintvm.plugin.$NAME."*.plist; do
    [ -e "$p" ] || continue
    launchctl bootout "$DOMAIN/$(basename "$p" .plist)" 2>/dev/null
    rm -f "$p"
  done
  # The reconcile agent belongs to all plugins: only if none is left.
  if [ "$(installed_plugins)" = 0 ]; then
    launchctl bootout "$DOMAIN/$RECONCILE" 2>/dev/null
    rm -f "$HOME/Library/LaunchAgents/$RECONCILE.plist"
    rm -rf "$DATA/plugins/.revoke"
    rmdir "$DATA/plugins" 2>/dev/null
  fi
  for acct in $(security dump-keychain 2>/dev/null | sed -n "s/.*\"acct\"<blob>=\"\($NAME\/[^\"]*\)\".*/\1/p" | sort -u); do
    security delete-generic-password -s org.flintvm.plugin -a "$acct" >/dev/null 2>&1
  done
  if [ -n "$DAEMON_PID" ]; then
    # VMs and images this run made (by owner, and the runner build).
    for id in $(api GET /v1/vms | jget - "[v['id'] for v in j['vms'] if v['name'].startswith('plugin.') and v['labels'].get('flint.owner','') in ('$INST',) ]" 2>/dev/null | tr -d '[]",'); do
      api DELETE "/v1/vms/$id?force=1" >/dev/null
    done
    for ref in $(api GET /v1/images | jget - "[i['reference'] for i in j['images'] if i['reference'].startswith('acc-runner-') or i.get('labels',{}).get('flint.owner','') == '$INST']" 2>/dev/null | tr -d '[]",'); do
      api DELETE "/v1/images/$ref" >/dev/null
    done
  fi
  stop_daemon
  if [ -d "$WORK/backup" ]; then
    rm -f "$DATA/state.db" "$DATA/state.db-wal" "$DATA/state.db-shm"
    cp -p "$WORK/backup/"state.db* "$DATA/" 2>/dev/null
  fi
  if [ -n "$USER_DAEMON" ]; then
    # Exactly as it ran before.
    nohup $USER_DAEMON >/dev/null 2>&1 &
    until_ok 30 "your flintvmd to come back" api GET /v1/info
  fi
  stop_hub
  [ -n "$SERVE_PID" ] && kill "$SERVE_PID" 2>/dev/null
  log "left behind"
  echo "   plugin jobs: $(our_jobs) · reconcile job: $(launchctl print "$DOMAIN/$RECONCILE" >/dev/null 2>&1 && echo loaded || echo none)"
  echo "   plugin plists: $(our_plists) · Keychain items: $(keychain_items)"
  echo "   plugin dir: $([ -e "$DATA/plugins/$NAME" ] && echo PRESENT || echo none) · hatchway host agents: $(hb_jobs) (before: $HB_JOBS_BEFORE)"
  if [ -n "${ACCEPTANCE_RESULTS:-}" ]; then
    printf '%s\n' "${RESULTS[@]}" | python3 -c 'import json,sys; print(json.dumps(dict(l.strip().split("=",1) for l in sys.stdin if "=" in l), indent=1))' >"$ACCEPTANCE_RESULTS"
  fi
  rm -rf "$WORK"
  [ $rc -eq 0 ] && echo "ACCEPTANCE PASSED in $(($(date +%s) - T0))s" || echo "ACCEPTANCE FAILED (exit $rc)"
  exit $rc
}
trap cleanup EXIT

# --- 1. flintvmd: this checkout's, on the real data dir -------------------------
log "flintvmd (this checkout) on ~/.flintvm"
mkdir -p "$WORK/backup"
cp -p "$DATA"/state.db* "$WORK/backup/" 2>/dev/null || true
ok "backed up state.db"
if [ -n "$USER_DAEMON_PID" ]; then
  n=$(api GET /v1/vms | jget - 'len(j["vms"])')
  [ "$n" = 0 ] || {
    USER_DAEMON=""
    die "your flintvmd has $n VMs; not replacing it"
  }
  kill "$USER_DAEMON_PID"
  for _ in $(seq 1 100); do kill -0 "$USER_DAEMON_PID" 2>/dev/null || break; sleep 0.2; done
  ok "stopped your idle flintvmd (restarted at the end)"
fi
start_daemon
ok "flintvmd $(api GET /v1/info | jget - 'j["version"]') with the restricted listener: $([ -S "$DATA/flintvmd-plugins.sock" ] && echo yes || echo NO)"

# --- 2. the runner guest image ------------------------------------------------
log "runner image (alpine + openssh + hatchway vm-agent)"
mkdir -p "$CACHE"
AGENT_SHA=$(shasum -a 256 "$VMAGENT" | cut -c1-16)
RUNNER="$CACHE/runner-$AGENT_SHA.ext4"
if [ ! -f "$RUNNER" ]; then
  mkdir -p "$WORK/runner"
  cp "$VMAGENT" "$WORK/runner/vm-agent"
  cat >"$WORK/runner/Flintfile" <<'EOF'
FROM alpine:3.21
RUN apk add --no-cache openssh-server && mkdir -p /rungate
COPY vm-agent /rungate/vm-agent
RUN chmod 755 /rungate/vm-agent
EOF
  REF="acc-runner-$$"
  "$FV" build -f "$WORK/runner/Flintfile" -t "$REF" >"$WORK/build.log" 2>&1 || {
    tail -20 "$WORK/build.log"
    die "flintvm build"
  }
  ROOTFS=$(api GET /v1/images | jget - "[i['rootfs'] for i in j['images'] if i['reference']=='$REF'][0]")
  cp "$ROOTFS" "$WORK/runner.ext4"
  chmod u+w "$WORK/runner.ext4" # the image store's copy is read-only
  "$E2/e2fsck" -fy "$WORK/runner.ext4" >"$WORK/e2fsck.log" 2>&1 || true
  "$E2/resize2fs" -M "$WORK/runner.ext4" >"$WORK/resize2fs.log" 2>&1 || {
    cat "$WORK/e2fsck.log" "$WORK/resize2fs.log"
    die "resize2fs"
  }
  BLOCKS=$("$E2/dumpe2fs" -h "$WORK/runner.ext4" 2>/dev/null | awk -F: '/^Block count/{print $2+0}')
  BSIZE=$("$E2/dumpe2fs" -h "$WORK/runner.ext4" 2>/dev/null | awk -F: '/^Block size/{print $2+0}')
  python3 -c "import os,sys; os.truncate(sys.argv[1], int(sys.argv[2]))" "$WORK/runner.ext4" $((BLOCKS * BSIZE))
  mv "$WORK/runner.ext4" "$RUNNER"
  api DELETE "/v1/images/$REF" >/dev/null || true
fi
RUNNER_SHA=$(shasum -a 256 "$RUNNER" | cut -d' ' -f1)
ok "runner-arm64.ext4 $(($(stat -f %z "$RUNNER") / 1048576)) MiB sha256:${RUNNER_SHA:0:12}"

# --- 3. a publisher: signed releases served over HTTPS --------------------------
log "publisher: signed releases on https://hatchway.example (throwaway key and CA)"
HUBP=$(free_port)
LINKP=$(free_port)
PUB="$WORK/pub"
mkdir -p "$PUB/acc" "$WORK/keys"
"$SIGN" keygen "$WORK/keys/acc" >/dev/null
KEY="$(tail -1 "$WORK/keys/acc.pub")"
# render VERSION RELEASE [VMD_DIGEST]: hatchway's template, for this test only
# renamed (hatchway-acceptance), pointed at the mock hub and loopback link,
# with min_flintvm lowered to this checkout's version.
render() {
  local v=$1 r=$2 d="$PUB/acc/$1"
  mkdir -p "$d"
  cp "$HB/hatchway-host" "$HB/vmd-flint" "$HB/vmlink" "$d/"
  cp "$HB/rungate-configd" "$d/rungate-configd-mac"
  cp "$RUNNER" "$d/runner-arm64.ext4"
  python3 - "$TEMPLATE" "$d" "$v" "$r" "$KEY" "$HUBP" "$LINKP" "${3:-}" "$("$FV" --version | awk '{print $2}')" <<'PY'
import hashlib, sys, os
tpl, d, v, r, key, hubp, linkp, vmd_digest, flintvm = sys.argv[1:]
sha = lambda f: hashlib.sha256(open(os.path.join(d, f), "rb").read()).hexdigest()
runner = sha("runner-arm64.ext4")
t = open(tpl).read()
for k, val in {
    "VERSION": v, "RELEASE": r, "BASE_URL": f"https://hatchway.example/acc/{v}",
    "MINISIGN_KEY": key, "TEAM_ID": "DEVTEAM000", "LINK_ADDR": f"127.0.0.1:{linkp}",
    "HOST_OUTBOUND": f'"hatchway.run:443", "127.0.0.1:{hubp}", "127.0.0.1:{linkp}"',
    "SHA256_RUNNER": runner, "SHA256_HOST": sha("hatchway-host"),
    "SHA256_VMD_FLINT": sha("vmd-flint"), "SHA256_VMLINK": sha("vmlink"),
    "SHA256_CONFIGD": sha("rungate-configd-mac"),
}.items():
    t = t.replace(f"@{k}@", val)
import re
assert not re.search(r"@[A-Z0-9_]+@", t), "unfilled placeholders"
t = t.replace('name = "hatchway"', 'name = "hatchway-acceptance"', 1)
t = t.replace('min_flintvm = "0.3.11"', f'min_flintvm = "{flintvm}"')
t = t.replace('"--hub", "https://hatchway.run"', f'"--hub", "http://127.0.0.1:{hubp}"')
# Never adopt this Mac's real `hosts connect` enrolment (adoption stops its
# vmlink agent): the helper looks for one in an empty directory instead.
legacy = os.path.join(os.path.dirname(os.path.dirname(os.path.dirname(d))), "no-legacy-host")
os.makedirs(legacy, exist_ok=True)
t = t.replace(f'login_args = ["login", "--protocol", "1", "--hub", "http://127.0.0.1:{hubp}"]',
              f'login_args = ["login", "--protocol", "1", "--hub", "http://127.0.0.1:{hubp}", "--legacy-dir", "{legacy}"]')
assert "--legacy-dir" in t, "the login must not see the real hatchway-host directory"
t = t.replace('origin = "https://hatchway.run"', f'origin = "https://127.0.0.1:{hubp}"')
if vmd_digest:
    t = t.replace(f'"--image-digest", "sha256:{runner}"', f'"--image-digest", "sha256:{vmd_digest}"')
open(os.path.join(d, "plugin.toml"), "w").write(t)
PY
  "$SIGN" sign "$WORK/keys/acc.key" "$d/plugin.toml" >/dev/null
}
publish() { cp "$PUB/acc/$1/plugin.toml" "$PUB/acc/plugin.toml" && cp "$PUB/acc/$1/plugin.toml.minisig" "$PUB/acc/plugin.toml.minisig"; }
render 1.0.0 1
grep -q -- '"--legacy-dir", "'"$WORK"'/no-legacy-host"' "$PUB/acc/1.0.0/plugin.toml" ||
  die "the test manifest must keep hatchway-host away from this Mac's real enrolment"
publish 1.0.0
"$SERVE" --dir "$PUB" --timeout 3600 >"$WORK/serve.out" 2>&1 &
SERVE_PID=$!
until_ok 20 "the release server" grep -q FLINTVM_PLUGIN_RESOLVE "$WORK/serve.out"
eval "$(grep '^export' "$WORK/serve.out")"
export FLINTVM_PLUGIN_CA_FILE FLINTVM_PLUGIN_RESOLVE
export FLINTVM_PLUGIN_TEST_LOOPBACK_HTTP=1 FLINTVM_NO_BROWSER=1
URL=https://hatchway.example/acc/plugin.toml
ok "release 1 (1.0.0) signed and served"
start_hub
ok "hatchway-host-mockhub on 127.0.0.1:$HUBP (device flow) and :$LINKP (runner link)"

# --- 4. fresh install: one approval, three healthy services ------------------
log "install (fresh): consent digest, one device approval, readiness"
DIGEST=$("$FV" plugin install "$URL" --publisher-key "$KEY" --set "host_name=$HOST_NAME" --plan --json | jget - 'j["digest"]')
t=$(now_ms)
"$FV" plugin install "$URL" --publisher-key "$KEY" --set "host_name=$HOST_NAME" --accept-plan-digest "$DIGEST" 2>&1 | sed 's/^/   | /'
t2=$(now_ms)
result install_s "$(secs "$t" "$t2")"
"$FV" plugin status "$NAME" --json >"$WORK/st.json"
INST=$(jget "$WORK/st.json" 'j["installation"]')
[ "$(jget "$WORK/st.json" 'j["state"]')" = active ] || die "not active"
[ "$(jget "$WORK/st.json" 'len(j["problems"])')" = 0 ] || die "problems: $(jget "$WORK/st.json" 'j["problems"]')"
READY=$(jget "$WORK/st.json" '[s["health"]["since_ms"] for s in j["services"] if s["service"]=="vmd-flint"][0]')
result daemon_ready_s "$(secs "$t" "$READY")"
ok "services: $(jget "$WORK/st.json" '", ".join(s["service"]+"="+s["health"]["state"] for s in j["services"])')"
curl -s "http://127.0.0.1:$HUBP/api/mock/state" >"$WORK/hub.json"
[ "$(jget "$WORK/hub.json" 'sum(1 for r in j["requests"] if r=="POST /api/device/start")')" = 1 ] || die "not exactly one device approval"
[ "$(jget "$WORK/hub.json" '"'"$LABEL"'" in j["runners"] and "'"$LABEL"'" in j["links"]')" = True ] || die "not enrolled and linked: $(cat "$WORK/hub.json")"
ok "one approval · enrolled as $LABEL · runner link up"
[ "$(keychain_items)" -ge 1 ] || die "no Keychain item"
ok "identity in the login Keychain ($(keychain_items) item) · jobs: $(our_jobs)"
"$FV" doctor 2>/dev/null | grep "plugin $NAME" | sed 's/^/   | /'

# --- 5. a box through vmd-flint, SSH over guest TCP 22 ------------------------
log "box through vmd-flint (mock hub → runner link → vmlink → vmd-flint → restricted listener)"
t=$(now_ms)
hub /api/mock/rpc '{"label":"'"$LABEL"'","request":{"Create":{"name":"acc-box","image":"runner","vcpus":1,"mem_mib":1024}}}' >"$WORK/create.json"
t2=$(now_ms)
# vmcore answers {"Created": VmRecord} (Get: {"Vm": …}); an error is {"Error": …}.
rec() { jget "$1" 'list(j["response"].values())[0]["'"$2"'"]'; }
rec "$WORK/create.json" state >/dev/null 2>&1 || die "create: $(cat "$WORK/create.json")"
result box_create_s "$(secs "$t" "$t2")"
ok "acc-box: $(rec "$WORK/create.json" state) (owner-stamped in flintvmd: $(api GET /v1/vms | jget - "[v['name'] for v in j['vms'] if v['labels'].get('flint.owner')=='$INST']"))"
# SSH as the hub's gateway does: with vmd-flint's platform key, first over a
# hub tunnel (hub dial → link → vmlink → vmd-flint), else straight to
# vmd-flint's loopback proxy (→ restricted listener guest.tcp 22 → sshd).
# SSH_PATH says which worked.
SSH_OPTS=(-o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o LogLevel=ERROR -o BatchMode=yes -o ConnectTimeout=10)
ssh_to() { perl -e 'alarm 30; exec @ARGV' ssh -i "$DATA/plugins/$NAME/state/id_ed25519" "${SSH_OPTS[@]}" -p "$1" root@127.0.0.1 \
  'echo "$(uname -sr) · alpine $(cat /etc/alpine-release)"'; }
ssh_box() { # ssh_box OUT
  local addr ep
  addr=$(hub /api/mock/tunnel '{"label":"'"$LABEL"'","box":"acc-box","port":22}' | jget - 'j["addr"]' 2>/dev/null)
  if [ -n "$addr" ] && ssh_to "${addr##*:}" >"$1" 2>"$1.err"; then
    SSH_PATH=hub
    return 0
  fi
  hub /api/mock/rpc '{"label":"'"$LABEL"'","request":{"Get":{"id":"acc-box"}}}' >"$WORK/get.json" || return 1
  ep=$(rec "$WORK/get.json" ssh_endpoint 2>/dev/null) || return 1
  ssh_to "${ep##*:}" >"$1" 2>>"$1.err" || return 1
  SSH_PATH=vmd-flint
}
ssh_diag() { # where SSH broke, hop by hop
  echo "   -- ssh client: $(tail -2 "$WORK/ssh.out.err" 2>/dev/null)"
  echo "   -- hub dial: $(tail -3 "$WORK/hub.err" 2>/dev/null)"
  local ep vm
  ep=$(rec "$WORK/create.json" ssh_endpoint 2>/dev/null)
  echo "   -- direct to vmd-flint's proxy $ep: $(ssh_to "${ep##*:}" 2>&1 && echo works)"
  vm=$(api GET /v1/vms | jget - "[v['id'] for v in j['vms'] if v['labels'].get('flint.owner')=='$INST'][0]" 2>/dev/null)
  echo "   -- in the guest:"
  api POST "/v1/vms/$vm/exec" '{"argv":["sh","-c","ps -o pid,args; netstat -ltn 2>/dev/null; ls -la /root/.ssh; tail -5 /var/log/vm-agent.log /var/log/sshd.log 2>/dev/null"]}' |
    python3 -c 'import json,sys,base64
for l in sys.stdin:
    try: f=json.loads(l)
    except Exception: continue
    if "data" in f: sys.stdout.write(base64.b64decode(f["data"]).decode(errors="replace"))' | sed 's/^/      /'
  for svc in vmd-flint vmlink; do
    echo "   -- $svc log:"
    tail -8 "$DATA/plugins/$NAME/logs/$svc.log" 2>/dev/null | cut -c1-240 | sed 's/^/      /'
  done
}
t=$(now_ms)
ON_TIMEOUT=ssh_diag until_ok 120 "SSH to acc-box" ssh_box "$WORK/ssh.out"
t2=$(now_ms)
result ssh_first_s "$(secs "$t" "$t2")"
ok "ssh root@acc-box via $SSH_PATH: $(cat "$WORK/ssh.out")"
result ssh_path "$SSH_PATH"

# --- 6. config push through configd -------------------------------------------
log "config push (hub → vmlink → configd)"
hub /api/mock/config '{"label":"'"$LABEL"'","doc":{"version":1,"files":[{"name":"limits.conf","content":"[Service]\nEnvironment=RUNGATE_MAX_RUNNING_BOXES=3 RUNGATE_MAX_BOXES=3\n","mode":420}],"units":[]}}' >"$WORK/ack.json"
jget "$WORK/ack.json" '"limits.conf" in j["ack"]["applied"] and not j["ack"].get("error")' | grep -q True || die "config: $(cat "$WORK/ack.json")"
grep -q RUNGATE_MAX_BOXES=3 "$DATA/plugins/$NAME/state/node/etc/systemd/system/vmd.service.d/maxboxes.conf" || die "limits.conf not applied"
ok "limits.conf applied (ack version $(jget "$WORK/ack.json" 'j["ack"]["version"]'))"

wait_linked() { until_ok 120 "vmlink to reconnect" sh -c "curl -s http://127.0.0.1:$HUBP/api/mock/state | grep -q '\"links\":\[\"$LABEL\"\]'"; }

# --- 7. upgrade to a second signed release (grants unchanged: no prompt) --------
log "upgrade to release 2 (1.0.1)"
render 1.0.1 2
publish 1.0.1
t=$(now_ms)
"$FV" plugin upgrade "$NAME" </dev/null 2>&1 | sed 's/^/   | /'
t2=$(now_ms)
result upgrade_s "$(secs "$t" "$t2")"
"$FV" plugin status "$NAME" --json >"$WORK/st.json"
[ "$(jget "$WORK/st.json" 'j["release"]')" = 2 ] || die "not on release 2"
wait_linked
until_ok 120 "SSH after the upgrade" ssh_box "$WORK/ssh.out"
ok "release 2 active, no prompt · acc-box still reachable over SSH"

# --- 8. a bad release rolls back by itself ----------------------------------------
log "bad release 3 (vmd-flint pinned to the wrong runner digest)"
render 1.0.2 3 "$(printf '0%.0s' $(seq 1 64))"
publish 1.0.2
t=$(now_ms)
if "$FV" plugin upgrade "$NAME" </dev/null >"$WORK/bad.out" 2>&1; then
  die "the bad release was accepted"
fi
t2=$(now_ms)
sed 's/^/   | /' "$WORK/bad.out"
grep -q "error\[upgrade_failed\]" "$WORK/bad.out" && grep -q "rolled back" "$WORK/bad.out" || die "no rollback"
result rollback_s "$(secs "$t" "$t2")"
"$FV" plugin status "$NAME" --json >"$WORK/st.json"
[ "$(jget "$WORK/st.json" 'j["release"], j["state"], j["last_failure"]["release"], j["last_failure"]["restored"]')" = "(2, 'active', 3, True)" ] ||
  die "after rollback: $(jget "$WORK/st.json" '[j["release"], j["state"], j["last_failure"]]')"
wait_linked
until_ok 120 "SSH after the rollback" ssh_box "$WORK/ssh.out"
ok "rolled back to release 2 without asking · acc-box reachable"
publish 1.0.1

# --- 9. restart survives login (and a flintvmd restart) -------------------------
log "re-login: every org.flintvm job booted out, then bootstrapped as at login"
PLISTS=$(ls "$HOME/Library/LaunchAgents"/org.flintvm.*.plist)
for p in $PLISTS; do launchctl bootout "$DOMAIN/$(basename "$p" .plist)" 2>/dev/null || true; done
sleep 2
[ "$(our_jobs)" = 0 ] || die "jobs still loaded after bootout"
ok "logged out: no plugin jobs"
t=$(now_ms)
for p in $PLISTS; do launchctl bootstrap "$DOMAIN" "$p"; done
problems() { "$FV" plugin status "$NAME" --json | jget - 'len(j["problems"])' | grep -qx 0; }
until_ok 120 "all services healthy after login" problems
wait_linked
until_ok 120 "SSH after login" ssh_box "$WORK/ssh.out"
t2=$(now_ms)
result relogin_s "$(secs "$t" "$t2")"
ok "logged in: services healthy, link up, acc-box reachable"

log "flintvmd restart"
stop_daemon
sleep 2
start_daemon
t=$(now_ms)
until_ok 120 "vmd-flint back on flintvmd" problems
hub /api/mock/rpc '{"label":"'"$LABEL"'","request":{"Get":{"id":"acc-box"}}}' >"$WORK/get.json"
STATE=$(rec "$WORK/get.json" state)
if [ "$STATE" != running ]; then
  hub /api/mock/rpc '{"label":"'"$LABEL"'","request":{"Start":{"id":"acc-box"}}}' >/dev/null
fi
until_ok 180 "SSH after the flintvmd restart" ssh_box "$WORK/ssh.out"
t2=$(now_ms)
result daemon_restart_s "$(secs "$t" "$t2")"
ok "sessions re-established (box was $STATE after the restart) · acc-box reachable"

# --- 10. offline removal, then the revoke completes ---------------------------------
log "offline removal (mock hub down)"
stop_hub
t=$(now_ms)
"$FV" plugin rm "$NAME" --purge --yes 2>&1 | tee "$WORK/rm.out" | sed 's/^/   | /'
t2=$(now_ms)
result offline_rm_s "$(secs "$t" "$t2")"
grep -q "remote identity pending" "$WORK/rm.out" || die "no pending revoke"
[ "$(our_jobs)" = 0 ] || die "plugin jobs left"
[ ! -e "$DATA/plugins/$NAME" ] || die "plugin dir left"
[ "$(our_plists)" = 0 ] || die "plists left"
[ "$(keychain_items)" = 1 ] || die "expected only the identity kept, found $(keychain_items)"
launchctl print "$DOMAIN/$RECONCILE" >/dev/null 2>&1 || die "the reconcile agent isn't loaded"
[ "$(plutil -extract StartInterval raw "$HOME/Library/LaunchAgents/$RECONCILE.plist")" = 900 ] || die "the reconcile agent doesn't retry"
ok "local state gone · identity kept · reconcile agent retries every 15 minutes"
"$FV" doctor 2>/dev/null | grep "plugin revokes" | sed 's/^/   | /'
log "hub back: the reconcile agent completes the revoke"
start_hub
t=$(now_ms)
launchctl kickstart "$DOMAIN/$RECONCILE"
until_ok 120 "the pending revoke" sh -c "[ ! -e '$DATA/plugins/.revoke/$INST' ]"
t2=$(now_ms)
result revoke_retry_s "$(secs "$t" "$t2")"
curl -s "http://127.0.0.1:$HUBP/api/mock/state" >"$WORK/hub.json"
[ "$(jget "$WORK/hub.json" '"'"$LABEL"'" in j["runners"]')" = False ] || die "still enrolled on the hub"
[ "$(keychain_items)" = 0 ] || die "Keychain items left"
ok "revoked on the hub · Keychain empty"
grep -q "acc-box" "$WORK/rm.out" && ok "rm listed acc-box as left under your control"
api DELETE "/v1/vms/$(api GET /v1/vms | jget - "[v['id'] for v in j['vms'] if v['labels'].get('flint.owner')=='$INST'][0]")?force=1" >/dev/null
ok "acc-box removed"
result passed true
