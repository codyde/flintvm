#!/usr/bin/env bash
# `flintvm plugin sign` and `index add` with the real login Keychain: the
# first run creates the key, later runs reuse it, the index key is made the
# same way, and `flintvm plugin install URL --plan` verifies against the key
# sign wrote into the manifest (by URL and by short name). Uses the
# throwaway publisher ID test.example and deletes only the Keychain items it
# created. Never touches an existing index key.
#
# It needs the real login Keychain (service org.flintvm.plugin-signing, which
# holds real publishing keys on a publisher's Mac) and can't be isolated from
# it, so it only runs when asked for explicitly, never on a Mac that holds
# real signing keys, and never from CI:
#
#   cargo build -p flint && cargo build -p flintvm-plugin --features fixtures --example serve
#   FLINTVM_PLUGIN_TEST_REAL_KEYCHAIN=1 tests/plugin-sign-mac.sh
set -euo pipefail
FLINT="${FLINT_DIR:-$(cd "$(dirname "$0")/.." && pwd)}"
FV="${FLINTVM:-$FLINT/target/debug/flintvm}"
SERVE="$FLINT/target/debug/examples/serve"
PUB=test.example
SVC=org.flintvm.plugin-signing
unset FLINTVM_SIGNING_KEY FLINTVM_PLUGIN_TEST_KEYCHAIN
ok() { printf '   ok  %s\n' "$*"; }
die() { printf '   FAIL %s\n' "$*" >&2; exit 1; }
has() { security find-generic-password -s "$SVC" -a "$1" >/dev/null 2>&1; }
[ "$(uname -s)" = Darwin ] || die "needs macOS (the login Keychain)"
if [ "${FLINTVM_PLUGIN_TEST_REAL_KEYCHAIN:-}" != 1 ]; then
  echo "skipped: uses the real login Keychain; set FLINTVM_PLUGIN_TEST_REAL_KEYCHAIN=1 on a Mac without real signing keys"
  exit 0
fi
has "$PUB" && die "a signing key for $PUB already exists in this Keychain; not touching it"
DO_INDEX=1
if has index; then
  echo "note: this Keychain already holds an index key; skipping the index part (it is never touched)"
  DO_INDEX=0
fi
W=$(mktemp -d /tmp/flintvm-sign.XXXXXX)
SERVE_PID=""
MADE=()
cleanup() {
  local rc=$?
  set +e
  [ -n "$SERVE_PID" ] && kill "$SERVE_PID" 2>/dev/null
  for a in "${MADE[@]}"; do
    security delete-generic-password -s "$SVC" -a "$a" >/dev/null 2>&1
    has "$a" && echo "   FAIL Keychain item $SVC/$a is still there" && rc=1
  done
  echo "   Keychain items left by this test: $(for a in "${MADE[@]}"; do has "$a" && echo "$a"; done | wc -l | tr -d ' ')"
  rm -rf "$W"
  exit $rc
}
trap cleanup EXIT

echo "== a manifest for publisher $PUB (no key in it yet)"
mkdir -p "$W/pub/sign-test" "$W/data"
cp /bin/echo "$W/pub/sign-test/agent"
SHA=$(shasum -a 256 "$W/pub/sign-test/agent" | cut -d' ' -f1)
M="$W/pub/sign-test/plugin.toml"
cat >"$M" <<EOF
schema = 1
name = "sign-test"
version = "1.0.0"
release = 1
min_flintvm = "0.3.11"
plugin_api = 1
description = "flintvm plugin sign test"

[publisher]
id = "$PUB"
website = "https://hatchway.example"
minisign_key = "RW-not-yet"
team_id = "TESTTEAM00"

[[artifacts]]
id = "agent"
kind = "executable"
target = "aarch64-apple-darwin"
url = "https://hatchway.example/sign-test/agent"
sha256 = "$SHA"

[[services]]
id = "agent"
artifact = "agent"
args = ["ready"]
restart = "on-failure"
throttle_seconds = 10
health = { kind = "report", expect = "ready", timeout_seconds = 15 }
EOF
ok "written"

echo "== first sign: creates the key in the Keychain"
MADE+=("$PUB")
"$FV" plugin sign "$M" >"$W/out" 2>"$W/err" || { cat "$W/out" "$W/err"; die "sign"; }
sed 's/^/   | /' "$W/err" "$W/out"
[ "$(wc -l <"$W/err" | tr -d ' ')" = 1 ] || die "expected exactly one line on stderr"
grep -q "^Created a signing key for $PUB in your Keychain. Public key: RW.* (also written into the manifest).$" "$W/err" || die "creation line"
has "$PUB" || die "no Keychain item"
KEY=$(sed -n 's/.*Public key: \(RW[^ ]*\) .*/\1/p' "$W/err")
grep -q "minisign_key = \"$KEY\"  # key ID " "$M" || die "key not in the manifest"
[ -f "$M.minisig" ] || die "no signature"
ok "Keychain item $SVC/$PUB created; manifest carries $KEY"

echo "== second sign: silent reuse"
cp "$M" "$W/before"
"$FV" plugin sign "$M" >"$W/out" 2>"$W/err" || die "second sign"
[ ! -s "$W/err" ] || { cat "$W/err"; die "the second run spoke on stderr"; }
cmp -s "$M" "$W/before" || die "the manifest changed"
"$FV" plugin sign --print-public-key --publisher "$PUB" >"$W/pub.key" 2>/dev/null
[ "$(sed -n 2p "$W/pub.key")" = "$KEY" ] || die "--print-public-key differs"
ok "same key, same manifest bytes; --print-public-key matches"

echo "== serve and install --plan against the auto-filled key"
"$SERVE" --dir "$W/pub" --timeout 600 >"$W/serve.out" 2>&1 &
SERVE_PID=$!
for _ in $(seq 1 50); do grep -q FLINTVM_PLUGIN_RESOLVE "$W/serve.out" 2>/dev/null && break; sleep 0.2; done
eval "$(grep '^export' "$W/serve.out")"
export FLINTVM_PLUGIN_CA_FILE FLINTVM_PLUGIN_RESOLVE
URL=https://hatchway.example/sign-test/plugin.toml
FLINTVM_DATA_DIR="$W/data" "$FV" plugin install "$URL" --publisher-key "$W/pub.key" --plan >"$W/plan" 2>&1 ||
  { tail -5 "$W/plan"; die "install --plan"; }
grep -q "Dry run" "$W/plan" || die "no dry run"
grep "Verified signature" "$W/plan" | sed 's/^/   | /'
ok "install --plan verifies by URL"

if [ "$DO_INDEX" = 1 ]; then
  echo "== index add: the index key is created the same way"
  MADE+=(index)
  "$FV" plugin index add sign-test "$URL" --index "$W/pub/index.toml" >"$W/out" 2>"$W/err" ||
    { cat "$W/out" "$W/err"; die "index add"; }
  sed 's/^/   | /' "$W/err" "$W/out"
  grep -q "^Created a signing key for the plugin index in your Keychain. Public key: RW" "$W/err" || die "index key line"
  has index || die "no index Keychain item"
  "$FV" plugin index add sign-test "$URL" --index "$W/pub/index.toml" >/dev/null 2>"$W/err" || die "index update"
  # (The TLS override note for the local server is expected; a key line is not.)
  ! grep -q "Created a signing key" "$W/err" || die "the second index run made another key"
  "$FV" plugin index show "$W/pub/index.toml" >"$W/show"
  sed 's/^/   | /' "$W/show"
  grep -q "index version 2 .*signature valid" "$W/show" || die "index show"
  IKEY=$("$FV" plugin index key 2>/dev/null | sed -n 2p)
  FLINTVM_DATA_DIR="$W/data" FLINTVM_PLUGIN_INDEX="$W/pub/index.toml" FLINTVM_PLUGIN_INDEX_KEY="$IKEY" \
    "$FV" plugin install sign-test --plan >"$W/plan" 2>&1 || { tail -5 "$W/plan"; die "install by name"; }
  grep -q "Dry run" "$W/plan" || die "no dry run by name"
  ok "index signed with its own Keychain key; install --plan by short name verifies"
fi
echo "SIGN KEYCHAIN PASSED"
