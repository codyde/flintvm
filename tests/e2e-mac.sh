#!/bin/bash
# Real-HVF end-to-end test for flint on an Apple silicon Mac.
#
#   tests/e2e-mac.sh
#
# Runs entirely in an isolated FLINT_DATA_DIR / FLINT_SOCKET / image store and
# cleans up every VMM it started, even on failure. Prints a PASS/FAIL table.
# Requires a signed flint-vmm and a guest kernel; see README/doctor.
set -uo pipefail

ROOT=$(cd "$(dirname "$0")/.." && pwd)
FLINT=${FLINT_BIN:-$ROOT/target/release/flint}
FLINTD=${FLINTD_BIN:-$ROOT/target/release/flintd}
TMP=$(mktemp -d "${TMPDIR:-/tmp}/flint-e2e.XXXXXX")

export FLINT_DATA_DIR="$TMP/data"
export FLINT_SOCKET="$TMP/data/flintd.sock"
export FLINT_IMAGE_STORE="$TMP/images"
export FLINTD

die() { echo "e2e: $*" >&2; exit 2; }

[ -x "$FLINT" ] || die "$FLINT not found (cargo build --release -p flint -p flintd -p flint-vmm-bin)"
[ -x "$FLINTD" ] || die "$FLINTD not found"
[ "$(uname -s)" = Darwin ] || die "this test needs macOS"
[ "$(uname -m)" = arm64 ] || die "this test needs Apple silicon"

if [ -z "${FLINT_KERNEL:-}" ]; then
  for candidate in \
    "$(ls -1 "$HOME"/.flint/kernels/flint-kernel-*-arm64 2>/dev/null | tail -1)" \
    "$HOME/flint/assets/vmlinux-flint" \
    "$HOME/.flint/assets/vmlinux" \
    "$HOME/flint/assets/vmlinux"; do
    if [ -n "$candidate" ] && [ -f "$candidate" ]; then FLINT_KERNEL=$candidate; break; fi
  done
fi
[ -n "${FLINT_KERNEL:-}" ] && [ -f "$FLINT_KERNEL" ] || die "no guest kernel; set FLINT_KERNEL"
export FLINT_KERNEL

if [ -z "${FLINT_AGENT:-}" ]; then
  for candidate in "$ROOT/dist/flint-agent-aarch64" "$HOME/.flint/assets/flint-agent"; do
    if [ -f "$candidate" ]; then FLINT_AGENT=$candidate; break; fi
  done
fi
[ -n "${FLINT_AGENT:-}" ] && [ -f "$FLINT_AGENT" ] || die "no flint-agent; run crates/flint-agent/scripts/build-agent.sh"
export FLINT_AGENT

cleanup() {
  "$FLINT" daemon stop >/dev/null 2>&1
  # Kill anything still holding a VM store under our temp data dir.
  for pid in $(pgrep -f "flint-vmm .*--store $TMP/data/vms" 2>/dev/null); do
    kill -TERM "$pid" 2>/dev/null
  done
  sleep 0.3
  for pid in $(pgrep -f "flint-vmm .*--store $TMP/data/vms" 2>/dev/null); do
    kill -KILL "$pid" 2>/dev/null
  done
  rm -rf "$TMP"
}
trap cleanup EXIT INT TERM

NOW_MS() { python3 -c 'import time;print(int(time.time()*1000))'; }
PASS=0
FAIL=0
LINE_MS=0
declare -a TABLE

pass() {
  local name=$1 elapsed=$(( $(NOW_MS) - LINE_MS ))
  PASS=$((PASS + 1))
  TABLE+=("PASS|$name|${elapsed} ms")
  printf '  ✓ %s (%s ms)\n' "$name" "$elapsed"
}
fail() {
  local name=$1 detail=${2:-} elapsed=$(( $(NOW_MS) - LINE_MS ))
  FAIL=$((FAIL + 1))
  TABLE+=("FAIL|$name|${elapsed} ms")
  printf '  ✗ %s (%s ms)%s\n' "$name" "$elapsed" "${detail:+ — $detail}"
}
begin() { LINE_MS=$(NOW_MS); printf '→ %s\n' "$1"; }

echo "flint e2e: data=$FLINT_DATA_DIR"
echo "kernel: $FLINT_KERNEL"
echo "agent:  $FLINT_AGENT"

# 1. pull ------------------------------------------------------------------
begin "pull alpine"
if out=$("$FLINT" pull alpine 2>&1); then pass "pull alpine"; else fail "pull alpine" "$(echo "$out" | tail -1)"; fi

# 2. run uname -------------------------------------------------------------
begin "run alpine -- uname -a"
out=$("$FLINT" run alpine -- uname -a 2>&1)
if [ $? -eq 0 ] && echo "$out" | grep -q aarch64; then
  pass "run uname (exit 0, aarch64)"
else
  fail "run uname" "$(echo "$out" | tail -2 | tr '\n' ' ')"
fi

# 3. boot a labelled VM and exec exit code ---------------------------------
begin "run -d labelled VM"
if out=$("$FLINT" run -d --name e2e --label suite=e2e --label team=dx alpine 2>&1); then
  pass "run -d --label"
else
  fail "run -d --label" "$(echo "$out" | tail -1)"
fi

begin "exec exit code"
"$FLINT" exec e2e -- sh -c 'exit 7' >/dev/null 2>&1
code=$?
if [ "$code" -eq 7 ]; then pass "exec propagates exit 7"; else fail "exec exit code" "got $code, want 7"; fi

# 4. cp both ways ----------------------------------------------------------
begin "cp up/down"
printf 'hello e2e\n' > "$TMP/file.txt"
if "$FLINT" cp "$TMP/file.txt" e2e:/tmp/e2e.txt >/dev/null 2>&1 &&
   [ "$("$FLINT" exec e2e -- cat /tmp/e2e.txt 2>/dev/null)" = "hello e2e" ] &&
   "$FLINT" cp e2e:/tmp/e2e.txt "$TMP/back.txt" >/dev/null 2>&1 &&
   cmp -s "$TMP/file.txt" "$TMP/back.txt"; then
  pass "cp file up and down"
else
  fail "cp file up and down"
fi

# 4b. directory copy both ways (tar over raw stdin; >2 MiB exercises streaming)
begin "cp directory up/down"
rm -rf "$TMP/tree" "$TMP/tree-back"
mkdir -p "$TMP/tree/sub"
printf 'tree file\n' > "$TMP/tree/a.txt"
printf 'nested\n' > "$TMP/tree/sub/b.txt"
dd if=/dev/zero of="$TMP/tree/sub/blob.bin" bs=1m count=3 2>/dev/null
if "$FLINT" cp "$TMP/tree" e2e:/tmp/tree >/dev/null 2>&1 &&
   [ "$("$FLINT" exec e2e -- sh -c 'wc -c < /tmp/tree/sub/blob.bin' 2>/dev/null | tr -d ' ')" = "3145728" ] &&
   "$FLINT" cp e2e:/tmp/tree "$TMP/tree-back" >/dev/null 2>&1 &&
   cmp -s "$TMP/tree/a.txt" "$TMP/tree-back/a.txt" &&
   cmp -s "$TMP/tree/sub/b.txt" "$TMP/tree-back/sub/b.txt" &&
   cmp -s "$TMP/tree/sub/blob.bin" "$TMP/tree-back/sub/blob.bin"; then
  pass "cp directory up and down (3 MiB blob)"
else
  fail "cp directory up and down"
fi

# 5. snapshot + fork 4 -----------------------------------------------------
begin "snapshot + fork"
if "$FLINT" snapshot e2e --name warm --label stage=warm >/dev/null 2>&1 &&
   out=$("$FLINT" fork warm -n 4 --name-prefix e2e- --json 2>&1) &&
   [ "$(echo "$out" | python3 -c 'import json,sys; print(len(json.load(sys.stdin)))')" = "4" ]; then
  pass "fork 4 from snapshot"
else
  fail "fork 4 from snapshot" "$(echo "${out:-snapshot}" | tail -1)"
fi

begin "clones running"
running=$("$FLINT" ls --json 2>/dev/null | python3 -c 'import json,sys; print(len([v for v in json.load(sys.stdin) if v["state"]=="running"]))')
if [ "$running" = "5" ]; then pass "5 running (parent + 4 clones)"; else fail "clones running" "got $running"; fi

# 6. labels filter ---------------------------------------------------------
begin "labels filter"
count=$("$FLINT" ls --json --filter label=suite=e2e 2>/dev/null | python3 -c 'import json,sys; print(len(json.load(sys.stdin)))')
if [ "$count" = "5" ]; then pass "label filter (5 VMs)"; else fail "label filter" "got $count, want 5"; fi

# 7. a fork got its own hostname from the combined restore sync ------------
begin "fork hostname"
clone=$("$FLINT" ls --json 2>/dev/null | python3 -c 'import json,sys; print(next(v["name"] for v in json.load(sys.stdin) if v["name"].startswith("e2e-")))')
got=$("$FLINT" exec "$clone" -- hostname 2>/dev/null)
if [ "$got" = "$clone" ]; then pass "fork hostname ($clone)"; else fail "fork hostname" "got '$got', want '$clone'"; fi

# 8. raw connect to the agent (5252) and ping ------------------------------
begin "connect 5252 + ping"
if python3 - "$FLINT" <<'PY'
import json, os, select, struct, subprocess, sys, time
flint = sys.argv[1]
p = subprocess.Popen([flint, "connect", "e2e", "5252"], stdin=subprocess.PIPE,
                     stdout=subprocess.PIPE, stderr=subprocess.PIPE)
frame = json.dumps({"op": "ping"}).encode()

def read_exact(n, deadline):
    buf = b""
    while len(buf) < n:
        remaining = deadline - time.time()
        if remaining <= 0:
            sys.exit("timeout reading the agent frame")
        r, _, _ = select.select([p.stdout], [], [], remaining)
        if not r:
            sys.exit("timeout reading the agent frame")
        chunk = os.read(p.stdout.fileno(), n - len(buf))
        if not chunk:
            err = p.stderr.read().decode(errors="replace").strip()
            sys.exit(f"connection closed before a frame: {err}")
        buf += chunk
    return buf

deadline = time.time() + 8
p.stdin.write(struct.pack(">I", len(frame)) + frame)
p.stdin.flush()
n = struct.unpack(">I", read_exact(4, deadline))[0]
event = json.loads(read_exact(n, deadline))
p.kill()
if event.get("kind") != "pong":
    sys.exit(f"unexpected frame: {event}")
PY
then pass "raw vsock connect + agent ping"; else fail "raw vsock connect + ping"; fi

# 9. snapshot list/inspect, prune no-op -----------------------------------
begin "snapshot metadata"
if "$FLINT" snapshots ls --json 2>/dev/null | python3 -c '
import json,sys
snaps=json.load(sys.stdin)
s=[x for x in snaps if x["name"]=="warm"][0]
assert s["labels"]["stage"]=="warm", s["labels"]
' && "$FLINT" snapshots inspect warm >/dev/null 2>&1; then
  pass "snapshot labels + inspect"
else
  fail "snapshot labels + inspect"
fi

# 9b. fork RNG divergence: 8 clones x 20 repetitions ------------------------
begin "fork 8 clones x20: /dev/urandom + getrandom all differ"
if python3 - "$FLINT" <<'PY'
import json, subprocess, sys
flint = sys.argv[1]
def run(args, timeout=30):
    return subprocess.run([flint] + args, capture_output=True, text=True, timeout=timeout)
def outputs(name):
    r = run(["exec", name, "--", "sh", "-c",
             "/sbin/flint-agent --getrandom 32; dd if=/dev/urandom bs=32 count=1 2>/dev/null | base64"])
    if r.returncode != 0:
        raise AssertionError(f"exec {name} rc={r.returncode} {r.stderr[:200]}")
    lines = [l.strip() for l in r.stdout.splitlines() if l.strip()]
    if len(lines) != 2:
        raise AssertionError(f"expected 2 RNG outputs from {name}, got {lines!r}")
    return lines
for rep in range(20):
    r = run(["fork", "warm", "-n", "8", "--name-prefix", "rng-", "--json"], timeout=60)
    if r.returncode != 0:
        raise AssertionError(f"rep {rep}: fork failed {r.stderr[:300]} {r.stdout[:200]}")
    vms = json.loads(r.stdout)
    names = [v["name"] for v in vms]
    try:
        all_out = []
        for name in names:
            all_out.extend(outputs(name))
        if len(all_out) != 16 or len(set(all_out)) != 16:
            raise AssertionError(f"rep {rep}: duplicate RNG output: {all_out}")
    finally:
        run(["rm", "-f"] + names, timeout=30)
print("20 reps x 8 clones: 16/16 unique outputs every rep")
PY
then pass "fork 8 clones x20: urandom + getrandom diverge"
else fail "fork RNG divergence"; fi

# 10. import a prebuilt disk (round-trip through the store) ----------------
begin "images import"
MKE2FS="$(dirname "$FLINT")/../share/flint/mke2fs"
[ -x "$MKE2FS" ] || MKE2FS=$(command -v mke2fs 2>/dev/null || true)
[ -n "$MKE2FS" ] || MKE2FS=$(ls /opt/homebrew/opt/e2fsprogs/sbin/mke2fs 2>/dev/null || true)
truncate -s 16m "$TMP/import.ext4"
"$MKE2FS" -q -t ext4 -F "$TMP/import.ext4" >/dev/null 2>&1
if [ -x "$MKE2FS" ] && "$FLINT" images import e2e-import "$TMP/import.ext4" --label origin=e2e >/dev/null 2>&1 &&
   "$FLINT" images --json | python3 -c '
import json,sys
imgs=json.load(sys.stdin)
assert any(i["reference"]=="e2e-import" and i["kind"]=="imported" for i in imgs), imgs
'; then
  pass "images import (ext4 validated)"
else
  fail "images import"
fi

# 10b. import a bootable disk, boot it, and reach the network ----------------
begin "imported disk + network"
rootfs=$("$FLINT" images --json 2>/dev/null | python3 -c '
import json,sys
print(next(i["rootfs"] for i in json.load(sys.stdin) if i["reference"].endswith("alpine:latest")))
')
if "$FLINT" images import e2e-bootable "$rootfs" >/dev/null 2>&1 &&
   "$FLINT" run -d --name e2e-net e2e-bootable >/dev/null 2>&1 &&
   "$FLINT" exec e2e-net -- sh -c 'wget -qO- -T 8 http://example.com' 2>/dev/null | grep -qi "Example Domain"; then
  pass "imported disk boots and reaches example.com"
else
  fail "imported disk + network"
fi

# 10c. disk persistence across stop + import --------------------------------
# Regression for the 1 MiB descriptor cap: large writes (4 MiB virtio-blk bios)
# were rejected with IOERR, so data files became holes and disks imported from
# a stopped VM were corrupt (python3 SIGSEGV, torn apt lists).
begin "disk persistence stop + import"
if "$FLINT" exec e2e -- sh -c 'mkdir -p /root/diag && for i in 1 2 3 4; do dd if=/dev/urandom of=/root/diag/f$i bs=1M count=16 status=none || exit 1; done && cd /root/diag && sha256sum f1 f2 f3 f4 > SUMS && sync' >/dev/null 2>&1; then
  "$FLINT" stop e2e >/dev/null 2>&1
  disk=$("$FLINT" ls --json 2>/dev/null | python3 -c 'import json,sys; print([v["rootfs"] for v in json.load(sys.stdin) if v["name"]=="e2e"][0])' 2>/dev/null)
  if [ -n "$disk" ] && "$FLINT" images import e2e-persist "$disk" >/dev/null 2>&1 &&
     "$FLINT" run -d --name e2e-persist-run e2e-persist >/dev/null 2>&1; then
    sleep 0.6
    if "$FLINT" exec e2e-persist-run -- sh -c 'cd /root/diag && sha256sum -c SUMS' >/dev/null 2>&1; then
      pass "data survives stop + import (4x16 MiB files verified)"
    else
      fail "data survives stop + import" "sha256sum -c failed in imported VM"
    fi
    "$FLINT" rm -f e2e-persist-run >/dev/null 2>&1
  else
    fail "data survives stop + import" "import or boot failed"
  fi
else
  fail "data survives stop + import" "could not write test data in guest"
fi

# 11. workspaces -----------------------------------------------------------
# Build a git-capable image once (alpine + apk add git) and import its disk, so
# the workspace repo steps work in the isolated image store.
begin "workspace git image"
if "$FLINT" run -d --name e2e-git alpine >/dev/null 2>&1 &&
   "$FLINT" exec e2e-git -- sh -c 'apk add --no-cache git busybox-extras socat >/dev/null 2>&1' >/dev/null 2>&1 &&
   "$FLINT" exec e2e-git -- git --version >/dev/null 2>&1 &&
   "$FLINT" stop e2e-git >/dev/null 2>&1; then
  disk=$("$FLINT" inspect e2e-git --json 2>/dev/null | python3 -c 'import json,sys; print(json.load(sys.stdin)["vm_dir"]+"/disk.img")')
  if [ -f "$disk" ] && "$FLINT" images import e2e-gitimg "$disk" >/dev/null 2>&1 &&
     "$FLINT" rm -f e2e-git >/dev/null 2>&1; then
    pass "workspace git image (apk add git -> import)"
  else
    fail "workspace git image" "import failed"
  fi
else
  fail "workspace git image"
fi

# A small host git repo with a runnable test.
mkdir -p "$TMP/repo" "$TMP/host"
(
  cd "$TMP/repo"
  git init -q
  git config user.email e2e@example.com
  git config user.name e2e
  git config commit.gpgsign false
  printf '#!/bin/sh\necho tests-pass\n' > test.sh
  chmod +x test.sh
  echo base > README.md
  dd if=/dev/urandom of=big-src.bin bs=1M count=16 2>/dev/null
  git add .
  git commit -qm base
)
BIG_SHA=$(shasum -a 256 "$TMP/repo/big-src.bin" | awk '{print $1}')

export E2E_SECRET=s3cret
begin "workspace create (repo + secrets)"
if out=$("$FLINT" workspace create e2ews --image e2e-gitimg --repo "$TMP/repo" \
      --secret API_KEY=env:E2E_SECRET --env FOO=bar --mount "$TMP/host:/work/h:ro" \
      --net allow:example.com 2>&1) &&
   "$FLINT" --json workspace inspect e2ews 2>/dev/null | python3 -c '
import json,sys
w=json.load(sys.stdin)
assert w["state"]=="running", w
assert w["repo_mode"]=="copy" and w["base_commit"], w
assert w["net"]=="allow:example.com", w
assert w["secrets"]==["API_KEY"], w
'; then
  pass "workspace create (repo, secret, env, mount, net policy)"
else
  fail "workspace create" "$(echo "$out" | tail -2 | tr '\n' ' ')"
fi

begin "workspace exec repo + secrets"
tests=$("$FLINT" workspace exec e2ews -- sh -c 'cd /work && sh test.sh' 2>/dev/null)
secretenv=$("$FLINT" workspace exec e2ews -- printenv API_KEY 2>/dev/null)
secretfile=$("$FLINT" workspace exec e2ews -- cat /run/secrets/API_KEY 2>/dev/null)
foo=$("$FLINT" workspace exec e2ews -- printenv FOO 2>/dev/null)
big_size=$("$FLINT" workspace exec e2ews -- sh -c 'wc -c < /work/big-src.bin' 2>/dev/null | tr -d ' \r')
big_sha=$("$FLINT" workspace exec e2ews -- sh -c 'sha256sum /work/big-src.bin' 2>/dev/null | awk '{print $1}')
if [ "$tests" = "tests-pass" ] && [ "$secretenv" = "s3cret" ] &&
   [ "$secretfile" = "s3cret" ] && [ "$foo" = "bar" ] &&
   [ "$big_size" = "16777216" ] && [ "$big_sha" = "$BIG_SHA" ]; then
  pass "workspace repo tests + secrets + 16 MiB repo file streamed"
else
  fail "workspace exec" "tests=$tests env=$secretenv file=$secretfile foo=$foo size=$big_size sha=$big_sha/$BIG_SHA"
fi

begin "workspace secrets set/ls/unset"
sec_set=0
if "$FLINT" workspace secrets set e2ews LIVE=now-live >/dev/null 2>&1 &&
   [ "$("$FLINT" workspace exec e2ews -- printenv LIVE 2>/dev/null)" = "now-live" ] &&
   "$FLINT" workspace secrets ls e2ews 2>/dev/null | grep -qx "LIVE" &&
   ! "$FLINT" workspace secrets ls e2ews 2>/dev/null | grep -q "now-live"; then
  sec_set=1
fi
if [ "$sec_set" = "1" ] &&
   "$FLINT" workspace secrets unset e2ews LIVE >/dev/null 2>&1 &&
   [ -z "$("$FLINT" workspace exec e2ews -- sh -c 'printenv LIVE; true' 2>/dev/null)" ] &&
   [ "$("$FLINT" workspace exec e2ews -- sh -c 'test -e /run/secrets/LIVE && echo present || echo gone' 2>/dev/null)" = "gone" ]; then
  pass "workspace secrets set/ls/unset (names only, live agent update)"
else
  fail "workspace secrets" "set=$sec_set"
fi

begin "workspace secrets scrub fail-closed"
# Block the agent's ability to clear secrets with the agent's e2e test hook,
# then assert both snapshot and warm stop refuse and leave the VM intact.
scrub_ok=0
if "$FLINT" workspace exec e2ews -- sh -c 'touch /run/flint-test-secrets-stuck' >/dev/null 2>&1; then
  snap_out=$("$FLINT" snapshot e2ews --name blocked 2>&1); snap_rc=$?
  stop_out=$("$FLINT" workspace stop e2ews 2>&1); stop_rc=$?
  state=$("$FLINT" --json workspace inspect e2ews 2>/dev/null | python3 -c 'import json,sys; print(json.load(sys.stdin)["state"])')
  still_secret=$("$FLINT" workspace exec e2ews -- printenv API_KEY 2>/dev/null)
  "$FLINT" workspace exec e2ews -- sh -c 'rm -f /run/flint-test-secrets-stuck' >/dev/null 2>&1
  # Once unblocked, the same live secret is scrubbed, confirmed empty, snapped,
  # and re-injected; a plain snapshot must succeed again.
  unblocked=$("$FLINT" --json snapshot e2ews --name scrubbed 2>&1)
  after_secret=$("$FLINT" workspace exec e2ews -- printenv API_KEY 2>/dev/null)
  if [ "$snap_rc" -ne 0 ] && echo "$snap_out" | grep -q "refusing to snapshot" &&
     echo "$snap_out" | grep -q -- "--allow-secrets-in-snapshot" &&
     [ "$stop_rc" -ne 0 ] && echo "$stop_out" | grep -q "refusing to snapshot" &&
     [ "$state" = "running" ] && [ "$still_secret" = "s3cret" ] &&
     echo "$unblocked" | grep -q '"name": *"scrubbed"' &&
     [ "$after_secret" = "s3cret" ]; then
    scrub_ok=1
  fi
fi
if [ "$scrub_ok" = "1" ]; then
  pass "secrets scrub fail-closed (snapshot + warm stop refused, override hint, re-injected on success)"
else
  fail "secrets scrub fail-closed" "snap_rc=$snap_rc stop_rc=$stop_rc state=$state secret=$still_secret"
fi

begin "workspace warm stop/resume"
"$FLINT" workspace exec e2ews -- sh -c 'echo kept > /work/persist.txt; (while true; do date +%s > /tmp/hb; sleep 1; done) >/dev/null 2>&1 & echo $! > /tmp/hbpid' >/dev/null 2>&1
sleep 2
"$FLINT" workspace stop e2ews >/dev/null 2>&1
warm=$("$FLINT" --json workspace inspect e2ews 2>/dev/null | python3 -c 'import json,sys; w=json.load(sys.stdin); print(w["state"], w["warm"])')
start_out=$("$FLINT" workspace start e2ews 2>&1)
pid=$("$FLINT" workspace exec e2ews -- cat /tmp/hbpid 2>/dev/null | tr -d '\r')
alive=$("$FLINT" workspace exec e2ews -- sh -c "kill -0 $pid 2>/dev/null && echo alive" 2>/dev/null)
persist=$("$FLINT" workspace exec e2ews -- cat /work/persist.txt 2>/dev/null)
secret_after=$("$FLINT" workspace exec e2ews -- printenv API_KEY 2>/dev/null)
if [ "$warm" = "stopped True" ] && [ "$alive" = "alive" ] &&
   [ "$persist" = "kept" ] && [ "$secret_after" = "s3cret" ]; then
  pass "workspace warm stop/resume (process intact, secrets re-injected)"
else
  fail "workspace warm stop/resume" "warm=$warm alive=$alive persist=$persist secret=$secret_after"
fi

begin "workspace fork 4"
if "$FLINT" workspace exec e2ews -- sh -c 'cd /work && echo ws-change > feature.txt' >/dev/null 2>&1 &&
   out=$("$FLINT" workspace fork e2ews -n 4 --name-prefix task- --json 2>&1) &&
   [ "$(echo "$out" | python3 -c 'import json,sys; print(len(json.load(sys.stdin)))')" = "4" ]; then
  pass "workspace fork 4"
else
  fail "workspace fork 4" "$(echo "${out:-fork}" | tail -1)"
fi
first=$("$FLINT" ls --json 2>/dev/null | python3 -c 'import json,sys; print(next(v["name"] for v in json.load(sys.stdin) if v["name"].startswith("task-")))')

begin "workspace fork secrets default clear"
fork_secret=$("$FLINT" workspace exec "$first" -- sh -c 'printenv API_KEY; echo done' 2>/dev/null | tr -d '\r' | tr '\n' '|')
if [ "$fork_secret" = "done|" ]; then pass "fork default clears secrets"; else fail "fork default secrets" "got $fork_secret"; fi

begin "workspace fork --keep-secrets"
if "$FLINT" workspace fork e2ews --clone-name kept --keep-secrets >/dev/null 2>&1 &&
   [ "$("$FLINT" workspace exec kept -- printenv API_KEY 2>/dev/null)" = "s3cret" ]; then
  pass "fork --keep-secrets re-injects"
else
  fail "fork --keep-secrets"
fi

begin "workspace diff + pull"
"$FLINT" workspace exec "$first" -- sh -c 'cd /work && echo fork-change > fork.txt' >/dev/null 2>&1
diff=$("$FLINT" workspace diff "$first" 2>&1)
if echo "$diff" | grep -q "fork-change" &&
   out=$("$FLINT" workspace pull "$first" --branch e2e-result 2>&1) &&
   [ "$(git -C "$TMP/repo" show e2e-result:fork.txt 2>/dev/null)" = "fork-change" ] &&
   [ -z "$(git -C "$TMP/repo" status --porcelain 2>/dev/null)" ]; then
  pass "workspace diff + pull branch (host worktree untouched)"
else
  fail "workspace diff + pull" "$(echo "${out:-$diff}" | tail -1)"
fi

begin "workspace cold stop/start + big file checksum"
"$FLINT" workspace exec e2ews -- sh -c 'echo cold-kept > /work/cold.txt && dd if=/dev/urandom of=/work/big.bin bs=1M count=32 status=none && (cd /work && sha256sum big.bin > big.sha)' >/dev/null 2>&1
"$FLINT" workspace stop e2ews --cold >/dev/null 2>&1 &&
  "$FLINT" workspace start e2ews >/dev/null 2>&1
cold_file=$("$FLINT" workspace exec e2ews -- cat /work/cold.txt 2>/dev/null)
cold_secret=$("$FLINT" workspace exec e2ews -- printenv API_KEY 2>/dev/null)
big_ok=$("$FLINT" workspace exec e2ews -- sh -c 'cd /work && sha256sum -c big.sha' 2>/dev/null)
if [ "$cold_file" = "cold-kept" ] && [ "$cold_secret" = "s3cret" ] &&
   echo "$big_ok" | grep -q "big.bin: OK"; then
  pass "workspace --cold keeps disk (32 MiB checksum), drops memory, re-injects secrets"
else
  fail "workspace cold stop/start" "file=$cold_file secret=$cold_secret big=$big_ok"
fi

begin "workspace live mount + fork guard"
LIVE="$TMP/live"
rm -rf "$LIVE"; mkdir -p "$LIVE"
live_ok=0
if "$FLINT" workspace create livews --image e2e-gitimg --mount "$LIVE:/work" >/dev/null 2>&1 &&
   "$FLINT" workspace exec livews -- sh -c 'echo from-guest > /work/from-guest.txt' >/dev/null 2>&1 &&
   [ "$(cat "$LIVE/from-guest.txt" 2>/dev/null)" = "from-guest" ] &&
   echo "from-host" > "$LIVE/from-host.txt" &&
   [ "$("$FLINT" workspace exec livews -- cat /work/from-host.txt 2>/dev/null)" = "from-host" ]; then
  # Warm stop/restore must keep the same share.
  "$FLINT" workspace stop livews >/dev/null 2>&1 &&
    "$FLINT" workspace start livews >/dev/null 2>&1
  kept=$("$FLINT" workspace exec livews -- cat /work/from-host.txt 2>/dev/null)
  "$FLINT" workspace exec livews -- sh -c 'echo after-resume > /work/after-resume.txt' >/dev/null 2>&1
  warm_ok=0
  if [ "$kept" = "from-host" ] && [ "$(cat "$LIVE/after-resume.txt" 2>/dev/null)" = "after-resume" ]; then
    warm_ok=1
  fi
  # Cold stop/start keeps the same share too.
  "$FLINT" workspace stop livews --cold >/dev/null 2>&1 &&
    "$FLINT" workspace start livews >/dev/null 2>&1
  cold_kept=$("$FLINT" workspace exec livews -- cat /work/from-host.txt 2>/dev/null)
  "$FLINT" workspace exec livews -- sh -c 'echo after-cold > /work/after-cold.txt' >/dev/null 2>&1
  if [ "$warm_ok" = "1" ] && [ "$cold_kept" = "from-host" ] &&
     [ "$(cat "$LIVE/after-cold.txt" 2>/dev/null)" = "after-cold" ]; then
    live_ok=1
  fi
fi
pull_live=$("$FLINT" workspace pull livews 2>&1); pull_rc=$?
"$FLINT" workspace fork livews --clone-name live-refused >/dev/null 2>&1; refused_rc=$?
"$FLINT" workspace fork livews --clone-name live-fork --allow-shared-writes >/dev/null 2>&1; allowed_rc=$?
fork_read=$("$FLINT" workspace exec live-fork -- cat /work/from-guest.txt 2>/dev/null)
if [ "$live_ok" = "1" ] && [ "$pull_rc" -ne 0 ] && echo "$pull_live" | grep -q "live host mount" &&
   [ "$refused_rc" -ne 0 ] && [ "$allowed_rc" -eq 0 ] && [ "$fork_read" = "from-guest" ]; then
  pass "live mount host<->guest, warm+cold restore, pull guard, fork --allow-shared-writes"
else
  fail "workspace live mount" "live=$live_ok pull_rc=$pull_rc refused=$refused_rc allowed=$allowed_rc read=$fork_read"
fi

begin "read-only mount fork"
RO="$TMP/ro-share"
rm -rf "$RO"; mkdir -p "$RO"
echo ro-data > "$RO/data.txt"
if "$FLINT" workspace create rows --image e2e-gitimg --mount "$RO:/work:ro" >/dev/null 2>&1 &&
   [ "$("$FLINT" workspace exec rows -- cat /work/data.txt 2>/dev/null)" = "ro-data" ] &&
   "$FLINT" workspace fork rows --clone-name ro-fork >/dev/null 2>&1 &&
   [ "$("$FLINT" workspace exec ro-fork -- cat /work/data.txt 2>/dev/null)" = "ro-data" ]; then
  pass "read-only mount forks without --allow-shared-writes"
else
  fail "read-only mount fork"
fi

begin "workspace idle auto-pause"
if "$FLINT" workspace create idlews --image e2e-gitimg --idle 1 >/dev/null 2>&1 &&
   "$FLINT" workspace exec idlews -- true >/dev/null 2>&1; then
  sleep 3
  istate=$("$FLINT" --json workspace inspect idlews 2>/dev/null | python3 -c 'import json,sys; print(json.load(sys.stdin)["state"])')
  if [ "$istate" = "paused" ] &&
     "$FLINT" workspace exec idlews -- sh -c 'echo resumed' >/dev/null 2>&1 &&
     [ "$("$FLINT" --json workspace inspect idlews 2>/dev/null | python3 -c 'import json,sys; print(json.load(sys.stdin)["state"])')" = "running" ]; then
    pass "workspace idle auto-pause + transparent resume"
  else
    fail "workspace idle" "state=$istate"
  fi
else
  fail "workspace idle"
fi

begin "workspace ports + idle resume"
HOST_PORT=$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1]); s.close()')
if "$FLINT" workspace create portws --image e2e-gitimg --idle 1 -p "$HOST_PORT:8080" >/dev/null 2>&1 &&
   "$FLINT" workspace exec portws -- sh -c 'mkdir -p /www && echo port-ok > /www/index.html && httpd -p 8080 -h /www' >/dev/null 2>&1; then
  sleep 0.5
  before=$(curl -s --max-time 3 "http://127.0.0.1:$HOST_PORT/index.html" 2>/dev/null)
  sleep 3
  pstate=$("$FLINT" --json workspace inspect portws 2>/dev/null | python3 -c 'import json,sys; w=json.load(sys.stdin); print(w["state"], w["ports"][0]["host"])')
  after=$(curl -s --max-time 5 "http://127.0.0.1:$HOST_PORT/index.html" 2>/dev/null)
  pstate2=$("$FLINT" --json workspace inspect portws 2>/dev/null | python3 -c 'import json,sys; print(json.load(sys.stdin)["state"])')
  if [ "$before" = "port-ok" ] && [ "$pstate" = "paused $HOST_PORT" ] &&
     [ "$after" = "port-ok" ] && [ "$pstate2" = "running" ]; then
    pass "workspace -p forward + idle pause resumed by curl"
  else
    fail "workspace ports/idle" "before=$before state=$pstate after=$after state2=$pstate2"
  fi
else
  fail "workspace ports/idle" "create or httpd failed"
fi

begin "plain VM + fork idle auto-pause"
idle_ok=0
idlebase_state=
fork_state=
fork_after=
resumed=
if "$FLINT" run -d --name idlebase --net none --idle 1 alpine >/dev/null 2>&1 &&
   "$FLINT" snapshot idlebase --name idlebase-snap >/dev/null 2>&1 &&
   "$FLINT" fork idlebase-snap --name idlefork --idle 3 >/dev/null 2>&1; then
  sleep 4.5
  idlebase_state=$("$FLINT" --json inspect idlebase 2>/dev/null | python3 -c 'import json,sys; w=json.load(sys.stdin); print(w["state"], w.get("paused_reason"))')
  fork_state=$("$FLINT" --json inspect idlefork 2>/dev/null | python3 -c 'import json,sys; w=json.load(sys.stdin); print(w["state"], w.get("paused_reason"))')
  ls_out=$("$FLINT" ls 2>/dev/null)
  resumed=$("$FLINT" exec idlefork -- sh -c 'echo idle-resumed' 2>/dev/null)
  fork_after=$("$FLINT" --json inspect idlefork 2>/dev/null | python3 -c 'import json,sys; w=json.load(sys.stdin); print(w["state"])')
  if [ "$idlebase_state" = "paused idle" ] && [ "$fork_state" = "paused idle" ] &&
     echo "$ls_out" | grep -q "paused (idle)" &&
     [ "$resumed" = "idle-resumed" ] && [ "$fork_after" = "running" ]; then
    idle_ok=1
  fi
fi
if [ "$idle_ok" = "1" ]; then
  pass "plain VM + fork --idle pauses (paused (idle)), exec resumes"
else
  fail "plain/fork idle" "base=$idlebase_state fork=$fork_state after=$fork_after resumed=$resumed"
fi
"$FLINT" rm -f idlebase idlefork >/dev/null 2>&1

begin "port-forward client keeps idle VM running"
FWD_PORT=$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1]); s.close()')
fwd_ok=0
active_state=
after_close=
fwd_create_rc=
fwd_httpd_rc=
fwd_create_out=
fwd_httpd_out=
fwd_create_out=$("$FLINT" run -d --name fwdidle --idle 1 -p "$FWD_PORT:8080" e2e-gitimg 2>&1); fwd_create_rc=$?
fwd_httpd_out=$("$FLINT" exec fwdidle -- sh -c 'mkdir -p /www && echo fwd-ok > /www/index.html && httpd -p 8080 -h /www' 2>&1); fwd_httpd_rc=$?
if [ "$fwd_create_rc" -eq 0 ] && [ "$fwd_httpd_rc" -eq 0 ]; then
  rm -f "$TMP/fwd-connected"
  python3 - "$FWD_PORT" "$TMP/fwd-connected" <<'PY' &
import socket, sys, time
s = socket.create_connection(("127.0.0.1", int(sys.argv[1])), timeout=5)
open(sys.argv[2], "w").write("ok")
time.sleep(2.5)
s.close()
PY
  hold_pid=$!
  for _ in $(seq 1 40); do
    [ -f "$TMP/fwd-connected" ] && break
    sleep 0.05
  done
  sleep 2.2
  active_state=$("$FLINT" --json inspect fwdidle 2>/dev/null | python3 -c 'import json,sys; print(json.load(sys.stdin)["state"])')
  wait "$hold_pid" 2>/dev/null
  # After the client disconnects the VM is idle again and pauses.
  sleep 2.0
  after_close=$("$FLINT" --json inspect fwdidle 2>/dev/null | python3 -c 'import json,sys; print(json.load(sys.stdin)["state"])')
  if [ "$active_state" = "running" ] && [ "$after_close" = "paused" ]; then
    fwd_ok=1
  fi
fi
if [ "$fwd_ok" = "1" ]; then
  pass "active port-forward client keeps VM running; disconnecting lets it pause"
else
  fail "port-forward idle" "active=$active_state after_close=$after_close create_rc=$fwd_create_rc httpd_rc=$fwd_httpd_rc create=$(echo "$fwd_create_out" | tail -1) httpd=$(echo "$fwd_httpd_out" | tail -1)"
fi
"$FLINT" rm -f fwdidle >/dev/null 2>&1

begin "flint mcp workspace tools"
mcp_out=$(python3 - "$FLINT" <<'PY'
import json, subprocess, sys
p = subprocess.Popen([sys.argv[1], "mcp"], stdin=subprocess.PIPE,
                     stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
def call(i, method, params=None):
    req = {"jsonrpc": "2.0", "id": i, "method": method}
    if params is not None:
        req["params"] = params
    p.stdin.write(json.dumps(req) + "\n")
    p.stdin.flush()
    return json.loads(p.stdout.readline())
r = call(1, "initialize", {"protocolVersion": "2024-11-05", "capabilities": {},
                           "clientInfo": {"name": "e2e", "version": "1"}})
assert r["result"]["serverInfo"]["name"] == "flint", r
tools = [t["name"] for t in call(2, "tools/list")["result"]["tools"]]
for want in ("workspace_create", "workspace_exec", "workspace_pull", "workspace_fork"):
    assert want in tools, tools
r = call(3, "tools/call", {"name": "workspace_exec",
                           "arguments": {"name": "e2ews", "command": "sh /work/test.sh"}})
text = r["result"]["content"][0]["text"]
assert r["result"]["isError"] is False and "tests-pass" in text and "[exit 0]" in text, text
big = "x" * 3_000_000
r = call(4, "tools/call", {"name": "workspace_write_file",
                           "arguments": {"name": "e2ews", "path": "/work/mcp-big.txt", "content": big}})
assert r["result"]["isError"] is False, r
r = call(5, "tools/call", {"name": "workspace_exec",
                           "arguments": {"name": "e2ews", "command": "wc -c < /work/mcp-big.txt"}})
text = r["result"]["content"][0]["text"]
assert "3000000" in text, text
p.stdin.close()
p.wait(timeout=5)
print("ok")
PY
)
if [ "$mcp_out" = "ok" ]; then pass "flint mcp workspace exec + 3 MiB write_file"; else fail "flint mcp" "$mcp_out"; fi

begin "workspace gc + list --size"
gc_ok=0
if "$FLINT" --json workspace gc 2>/dev/null | python3 -c '
import json,sys
r=json.load(sys.stdin)
w=[x for x in r["workspaces"] if x["name"]=="e2ews"][0]
assert w["disk_bytes"]>0, w
assert not any("ws-fork-" in p for p in r["pruned"]), r
'; then
  gc_ok=1
fi
# Remove all forks; the last one's removal GCs its ws-fork checkpoint.
forks=$("$FLINT" ls --json 2>/dev/null | python3 -c 'import json,sys; print(" ".join(v["name"] for v in json.load(sys.stdin) if v["name"].startswith("task-") or v["name"]=="kept"))')
[ -n "$forks" ] && "$FLINT" rm -f $forks >/dev/null 2>&1
left=$("$FLINT" --json snapshots ls --vm e2ews 2>/dev/null | python3 -c 'import json,sys; print(len([s for s in json.load(sys.stdin) if s["name"].startswith("ws-fork-")]))')
sized=$("$FLINT" --json workspace ls --size 2>/dev/null | python3 -c 'import json,sys; w=[x for x in json.load(sys.stdin) if x["name"]=="e2ews"][0]; print(w["disk_bytes"])')
if [ "$gc_ok" = "1" ] && [ "$left" = "0" ] && [ "$sized" -gt 0 ] 2>/dev/null; then
  pass "workspace gc (no live checkout pruned), fork snapshot GC, ls --size"
else
  fail "workspace gc" "gc=$gc_ok ws-fork-left=$left disk=$sized"
fi

# 11d. exec streams stdin before EOF, returns despite background stdio; -d ---
begin "exec stdin streaming + EOF"
if python3 - "$FLINT" <<'PY'
import os, select, subprocess, sys, time
flint = sys.argv[1]
p = subprocess.Popen([flint, "exec", "e2e-net", "--", "sh", "-c", "cat; echo EOF"],
                     stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
def read_until(marker, deadline):
    buf = b""
    while marker not in buf:
        remaining = deadline - time.time()
        if remaining <= 0:
            sys.exit(f"timeout waiting for {marker!r}; got {buf!r}")
        r, _, _ = select.select([p.stdout], [], [], remaining)
        if not r:
            sys.exit("timeout reading exec stdout")
        chunk = os.read(p.stdout.fileno(), 1024)
        if not chunk:
            sys.exit(f"exec closed early; got {buf!r}, stderr={p.stderr.read()!r}")
        buf += chunk
    return buf
t0 = time.time()
p.stdin.write(b"alpha\n"); p.stdin.flush()
out = read_until(b"alpha", time.time() + 3)
if time.time() - t0 > 2.0:
    sys.exit(f"first stdin line was delayed: {time.time()-t0:.2f}s")
p.stdin.write(b"beta\n"); p.stdin.flush()
p.stdin.close()
out += read_until(b"EOF", time.time() + 3)
if b"alpha" not in out or b"beta" not in out or b"EOF" not in out:
    sys.exit(f"unexpected output: {out!r}")
rc = p.wait(timeout=5)
if rc != 0:
    sys.exit(f"exec exit {rc}")
PY
then pass "exec streams stdin before EOF (low latency, EOF semantics)"
else fail "exec stdin streaming"; fi

begin "exec returns with background child; -d prints pid"
if python3 - "$FLINT" <<'PY'
import subprocess, sys, time
flint = sys.argv[1]
t0 = time.time()
r = subprocess.run([flint, "exec", "e2e-net", "--", "sh", "-c",
                    "echo bg-ready; (sleep 30) &"], capture_output=True, text=True, timeout=6)
elapsed = time.time() - t0
if r.returncode != 0 or "bg-ready" not in r.stdout or elapsed > 3.0:
    sys.exit(f"background exec hung/failed: rc={r.returncode} {elapsed:.2f}s out={r.stdout!r} err={r.stderr!r}")
d = subprocess.run([flint, "exec", "-d", "e2e-net", "--", "sleep", "30"],
                   capture_output=True, text=True, timeout=10)
pid = d.stdout.strip()
if d.returncode != 0 or not pid.isdigit():
    sys.exit(f"detach failed: rc={d.returncode} out={d.stdout!r} err={d.stderr!r}")
alive = subprocess.run([flint, "exec", "e2e-net", "--", "sh", "-c", f"kill -0 {pid} && echo alive"],
                       capture_output=True, text=True, timeout=10)
if "alive" not in alive.stdout:
    sys.exit(f"detached pid {pid} not running: {alive.stdout!r} {alive.stderr!r}")
subprocess.run([flint, "exec", "e2e-net", "--", "sh", "-c", f"kill -9 {pid} 2>/dev/null || true"],
               stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=10)
PY
then pass "exec returns without waiting for inherited stdio; -d prints live PID"
else fail "exec background + detach"; fi

# 11e. connect reliability: 50 sequential + 10 concurrent TCP echo sessions --
begin "connect 50 sequential + 10 concurrent echo"
"$FLINT" run -d --name e2e-conn e2e-gitimg >/dev/null 2>&1
conn_ready=0
if "$FLINT" exec e2e-conn -- sh -c 'socat TCP-LISTEN:7001,reuseaddr,fork EXEC:/bin/cat >/dev/null 2>&1 & socat VSOCK-LISTEN:7000,reuseaddr,fork TCP:127.0.0.1:7001 >/dev/null 2>&1 & sleep 0.4; true' >/dev/null 2>&1; then
  conn_ready=1
fi
if [ "$conn_ready" = "1" ] && python3 - "$FLINT" <<'PY'
import concurrent.futures, subprocess, sys
flint = sys.argv[1]
def echo_once(payload):
    r = subprocess.run([flint, "connect", "e2e-conn", "7000"],
                       input=payload, capture_output=True, timeout=12)
    if r.returncode != 0:
        raise AssertionError(f"connect rc={r.returncode} err={r.stderr[:300]!r}")
    if r.stdout != payload:
        raise AssertionError(f"byte mismatch: sent {len(payload)} got {len(r.stdout)} {r.stdout[:80]!r}")
    return True
for i in range(50):
    echo_once(f"seq-{i}-".encode() + b"a" * 128)
def one(i):
    return echo_once(f"conc-{i}-".encode() + bytes([i]) * 2048)
with concurrent.futures.ThreadPoolExecutor(max_workers=10) as ex:
    list(ex.map(one, range(10)))
PY
then pass "connect 50 sequential + 10 concurrent sessions byte-exact"
else fail "connect sequential/concurrent echo" "guest socat setup failed or session mismatch"
fi

# 11g. post-restore --on-fork hook + --env overrides ------------------------
begin "snapshot/fork --on-fork + --env"
"$FLINT" run -d --name e2e-hook e2e-gitimg >/dev/null 2>&1
hook_ok=0
if "$FLINT" snapshot e2e-hook --name hooksnap \
      --on-fork 'printf "%s|%s|%s|%s\n" "$FLINT_FORK_INDEX" "$FLINT_VM_NAME" "$FLINT_PARENT" "$DB_HOST" > /tmp/hook.txt; cat /run/flint/env >> /tmp/hook.txt' \
      --env DB_HOST=snap-db >/dev/null 2>&1 &&
   "$FLINT" fork hooksnap -n 2 --name-prefix hook- >/dev/null 2>&1; then
  names=$("$FLINT" ls --json 2>/dev/null | python3 -c 'import json,sys; print(" ".join(v["name"] for v in json.load(sys.stdin) if v["name"].startswith("hook-") and v["name"] != "hook-over"))')
  ok=1
  for c in $names; do
    out=$("$FLINT" exec "$c" -- cat /tmp/hook.txt 2>/dev/null)
    first=$(printf '%s\n' "$out" | head -1)
    [ "$(printf '%s\n' "$first" | cut -d'|' -f2)" = "$c" ] || ok=0
    [ "$(printf '%s\n' "$first" | cut -d'|' -f3)" = "e2e-hook/hooksnap" ] || ok=0
    [ "$(printf '%s\n' "$first" | cut -d'|' -f4)" = "snap-db" ] || ok=0
    printf '%s\n' "$out" | grep -qx "DB_HOST=snap-db" || ok=0
    [ "$("$FLINT" exec "$c" -- printenv DB_HOST 2>/dev/null)" = "snap-db" ] || ok=0
  done
  got_idxs=$(for c in $names; do "$FLINT" exec "$c" -- sh -c 'head -1 /tmp/hook.txt | cut -d"|" -f1' 2>/dev/null; done | sort | tr '\n' ' ')
  [ "$got_idxs" = "0 1 " ] || ok=0
  if [ "$ok" = "1" ] &&
     "$FLINT" fork hooksnap --name hook-over --on-fork 'printf "override:%s|%s\n" "$FLINT_FORK_INDEX" "$DB_HOST" > /tmp/hook.txt' --env DB_HOST=fork-db >/dev/null 2>&1 &&
     [ "$("$FLINT" exec hook-over -- cat /tmp/hook.txt 2>/dev/null)" = "override:0|fork-db" ] &&
     [ "$("$FLINT" exec hook-over -- printenv DB_HOST 2>/dev/null)" = "fork-db" ]; then
    hook_ok=1
  fi
fi
if [ "$hook_ok" = "1" ]; then pass "snapshot default + per-fork --on-fork hook and --env overrides"; else fail "on-fork hook + env"; fi

begin "workspace fork --on-fork + --env"
if "$FLINT" workspace fork e2ews --clone-name wshook \
      --on-fork 'printf "%s|%s|%s\n" "$FLINT_FORK_INDEX" "$FLINT_VM_NAME" "$DB_HOST" > /work/wshook.txt' \
      --env DB_HOST=ws-db >/dev/null 2>&1 &&
   [ "$("$FLINT" workspace exec wshook -- cat /work/wshook.txt 2>/dev/null)" = "0|wshook|ws-db" ] &&
   [ "$("$FLINT" workspace exec wshook -- printenv DB_HOST 2>/dev/null)" = "ws-db" ]; then
  pass "workspace fork --on-fork + --env"
else
  fail "workspace fork --on-fork + --env"
fi

# 12. clean up -------------------------------------------------------------
begin "rm all"
"$FLINT" workspace rm e2ews --force >/dev/null 2>&1
"$FLINT" workspace rm idlews --force >/dev/null 2>&1
"$FLINT" workspace rm portws --force >/dev/null 2>&1
"$FLINT" workspace rm livews --force >/dev/null 2>&1
"$FLINT" workspace rm rows --force >/dev/null 2>&1
names=$("$FLINT" ls --json 2>/dev/null | python3 -c 'import json,sys; print(" ".join(v["name"] for v in json.load(sys.stdin)))')
if "$FLINT" rm -f $names >/dev/null 2>&1 &&
   [ "$("$FLINT" ls --json 2>/dev/null | python3 -c 'import json,sys; print(len(json.load(sys.stdin)))')" = "0" ]; then
  pass "rm all VMs"
else
  fail "rm all VMs"
fi

"$FLINT" daemon stop >/dev/null 2>&1

echo
echo "──────────────────────────────────────────────"
printf '%-6s %-38s %s\n' "RESULT" "STEP" "TIME"
for row in "${TABLE[@]}"; do
  IFS='|' read -r status name ms <<< "$row"
  printf '%-6s %-38s %s\n' "$status" "$name" "$ms"
done
echo "──────────────────────────────────────────────"
echo "$PASS passed, $FAIL failed"
[ "$FAIL" -eq 0 ]
