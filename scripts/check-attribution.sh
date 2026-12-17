#!/bin/sh
# Verify third-party attribution and license materials are complete.
# Run by CI and by scripts/release.sh before a release is produced.
set -eu

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
fail=0
missing() { echo "attribution-check: $*" >&2; fail=1; }

# --- notice + component files ---------------------------------------------
[ -f NOTICE ] || missing "NOTICE is missing"
[ -f THIRD_PARTY.md ] || missing "THIRD_PARTY.md is missing"
[ -f LICENSE ] || missing "LICENSE is missing (Apache-2.0)"
[ -f third_party/licenses/crosvm-LICENSE.txt ] || missing "crosvm BSD license text is missing"
[ -f third_party/licenses/ignition-NOTICE.txt ] || missing "upstream ignition NOTICE is missing"
[ -f third_party/licenses/firecracker-NOTICE.txt ] || missing "upstream Firecracker NOTICE is missing"
[ -f third_party/dependency-licenses.tsv ] || missing "dependency license list is missing"
[ -s third_party/licenses/rust-dependencies.txt ] || missing "run python3 scripts/rust-notices.py"
awk -F '\t' 'NR == FNR { seen[$0]=1; next }
    FNR > 1 && !(($1 " " $2) in seen) { print "Missing crate notice: " $1, $2; bad=1 }
    END { exit bad }' third_party/licenses/rust-dependencies.txt third_party/dependency-licenses.tsv \
  || missing "regenerate Rust notices"
[ -f docs/license-audit.md ] || missing "docs/license-audit.md is missing"
[ -f about.toml ] || missing "about.toml (cargo-about config) is missing"

if [ -f NOTICE ]; then
  while IFS='|' read -r needle what; do
    grep -qF -- "$needle" NOTICE || missing "NOTICE does not mention $what"
  done <<'EOF'
0282ea0f317e6fc8992acc330af797d857422888|ignition commit 0282ea0f317e6fc8992acc330af797d857422888
Vadim Likholetov|ignition copyright holder
Most of flint's VMM crate code derives from ignition|that most VMM crate code derives from ignition
5b6dc943c3534649b98721cbf9ce241280d817b0|libkrun commit 5b6dc943c3534649b98721cbf9ce241280d817b0
crosvm|crosvm (BSD-3-Clause) attribution
BSD-style license|the BSD license text reference
Amazon.com|AWS Firecracker copyright
microvm-kernel-ci-aarch64-6.1.config|Firecracker kernel config origin
rust-vmm|rust-vmm crates
smoltcp|smoltcp (0BSD)
GPL-2.0|Linux/e2fsprogs GPL-2.0 notice
e2fsprogs|e2fsprogs attribution
EOF
fi

# --- license fields on workspace crates -----------------------------------
for f in crates/*/Cargo.toml Cargo.toml; do
  grep -q '^license' "$f" || missing "$f has no license field"
done

# --- modification notices on derived source files -------------------------
for crate in arch hvf devices vmm vmnet sandbox flint-vmm; do
  [ -d "crates/$crate" ] || continue
  # shellcheck disable=SC2044
  for f in $(find "crates/$crate" -name '*.rs' -type f); do
    # Derived files carry a modification notice; files flint wrote from scratch
    # inside these crates say so explicitly instead of claiming a derivation.
    head -n 12 "$f" | grep -q -E 'Modified by the flint authors|Original flint code \(not derived from ignition\)' \
      || missing "$f lacks a modification notice (Modified by the flint authors) or an original-code header (Original flint code (not derived from ignition))"
  done
done
[ -d crates/devices/src/virtio/fs ] || missing "crates/devices/src/virtio/fs is missing"
# shellcheck disable=SC2044
for f in $(find crates/devices/src/virtio/fs -name '*.rs' -type f); do
  head -n 12 "$f" | grep -q 'crosvm' \
    || missing "$f lacks the crosvm/libkrun attribution notice"
done

# --- kernel config + source bundle ----------------------------------------
head -n 8 images/kernel/config-flint-aarch64 | grep -q 'Firecracker' \
  || missing "images/kernel/config-flint-aarch64 lacks the Firecracker derivation notice"
grep -q 'COPYING.linux' images/kernel/source-bundle.sh \
  || missing "kernel source-bundle.sh does not include COPYING.linux"
grep -q 'sha=' scripts/build-e2fsprogs.sh \
  || missing "scripts/build-e2fsprogs.sh does not pin the e2fsprogs source sha256"

if [ "$fail" -ne 0 ]; then
  echo "attribution-check: FAILED" >&2
  exit 1
fi
echo "attribution-check: OK (NOTICE, THIRD_PARTY.md, licenses, headers, kernel/e2fsprogs source notices)"
