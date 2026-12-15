#!/bin/bash
# Exercise a release, including the real non-root agent image (~3 GB).
# Run on Apple silicon: timeout 600 bash tests/ftue-mac.sh dist/*.tar.gz
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
archive="$(cd "$(dirname "${1:?pass the release tarball}")" && pwd)/$(basename "$1")"
tmp=$(mktemp -d /tmp/flintvm-ftue.XXXXXX)
cleanup() {
  if [ -S "$tmp/.flintvm/flintvmd.sock" ]; then
    env -i HOME="$tmp" PATH="$tmp/.flintvm/bin:/usr/bin:/bin:/usr/sbin:/sbin" sh -c '
      flintvm rm -f trial 2>/dev/null
      flintvm workspace rm demo --force 2>/dev/null
      flintvm workspace rm basic --force 2>/dev/null
      flintvm daemon stop' || :
  fi
  # A failed build can leave an unnamed VM after flintvmd exits. Restrict
  # cleanup to processes launched from this test's private installation.
  for pid in $(pgrep -f "^$tmp/.flintvm/bin/flintvm-vmm " 2>/dev/null); do
    kill -TERM "$pid" 2>/dev/null || :
  done
  rm -rf "$tmp"
}
trap cleanup EXIT
cd "$tmp"
cat > journey.zsh <<'ZSH'
set -eo pipefail
sh "$INSTALLER" --from "$ARCHIVE" --no-modify-path
test ! -e .zshrc
sh "$INSTALLER" --from "$ARCHIVE"
sh "$INSTALLER" --from "$ARCHIVE"
test "$(grep -c '^# flintvm$' .zshrc)" = 1
test "$(grep -c 'flintvm/bin' .zshrc)" = 1
source .zshrc
flintvm
# The 0.1 name still works, with a one-line note.
flint version 2>flint-shim.txt | grep -q '^flintvm '
grep -q 'flint is now flintvm' flint-shim.txt
flintvm doctor | tee doctor.txt
grep -q '~/.flintvm/share/flintvm/mke2fs' doctor.txt
grep -q 'all .* checks passed' doctor.txt
test -x .flintvm/share/flintvm/debugfs
echo 'uname -m' | flintvm run
flintvm pull alpine --refresh
test "$(flintvm run alpine -- uname -m </dev/null)" = aarch64
flintvm workspace create basic
flintvm workspace rm basic

# Start the daemon outside the repo: --repo . must use the client's cwd.
mkdir repo
cd repo
git init -q
echo base > sample
git add sample
git -c user.name=Test -c user.email=test@example.org commit -qm base
time flintvm workspace create demo --image agent --repo .
flintvm workspace exec demo -- id </dev/null
flintvm workspace fork demo --clone-name trial
flintvm workspace exec trial -- sh -c 'cd /work && echo second >> sample' </dev/null
flintvm workspace diff trial | tee ../diff.txt
grep -q '^+second' ../diff.txt
flintvm workspace pull trial --branch result
git show result:sample
test "$(git show result:sample | tail -1)" = second
test "$(cat sample)" = base
flintvm rm -f trial
flintvm workspace rm demo
time flintvm pull agent
echo 'PASS: agent fork → diff → branch'
ZSH
env -i HOME="$tmp" PATH=/usr/bin:/bin:/usr/sbin:/sbin SHELL=/bin/zsh FLINTVM_RUN_DIR="$tmp/run" \
  INSTALLER="$root/install.sh" ARCHIVE="$archive" zsh journey.zsh </dev/null
