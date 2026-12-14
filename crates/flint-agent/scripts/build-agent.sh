#!/bin/bash
# Build the reproducible static guest agent.
#
#   crates/flint-agent/scripts/build-agent.sh
#
# Emits, in <repo>/dist (override with OUT_DIR):
#   flint-agent-aarch64           static aarch64-musl PID 1 / vsock agent
#   flint-agent-aarch64.sha256    sha256 of the binary, coreutils format
#
# Works on macOS and on a Linux host with the aarch64-unknown-linux-musl
# target installed (`rustup target add aarch64-unknown-linux-musl`). Extra
# arguments are passed to cargo (e.g. `-j 4`).
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/../../.." && pwd)
OUT=${OUT_DIR:-$ROOT/dist}
TARGET=aarch64-unknown-linux-musl
BIN=$ROOT/crates/flint-agent/target/$TARGET/release/flint-agent

# Reproducibility: remap absolute build paths out of the binary. RUSTFLAGS
# takes precedence over the crate's .cargo/config.toml rustflags, so restate
# the musl link settings here.
export RUSTFLAGS="-C link-self-contained=yes -C target-feature=+crt-static \
-C remap-path-prefix=$ROOT=/flint \
-C remap-path-prefix=${CARGO_HOME:-$HOME/.cargo}=/cargo"
export CARGO_INCREMENTAL=0

echo "building flint-agent ($TARGET)"
(cd "$ROOT/crates/flint-agent" && cargo build --release --target "$TARGET" "$@")

mkdir -p "$OUT"
install -m 0755 "$BIN" "$OUT/flint-agent-aarch64"

if command -v sha256sum >/dev/null 2>&1; then
  SHA=$(sha256sum "$OUT/flint-agent-aarch64" | cut -d' ' -f1)
else
  SHA=$(shasum -a 256 "$OUT/flint-agent-aarch64" | cut -d' ' -f1)
fi
printf '%s  %s\n' "$SHA" "flint-agent-aarch64" >"$OUT/flint-agent-aarch64.sha256"

SIZE=$(wc -c <"$OUT/flint-agent-aarch64" | tr -d ' ')
echo "wrote $OUT/flint-agent-aarch64 ($SIZE bytes)"
echo "      $OUT/flint-agent-aarch64.sha256 ($SHA)"
