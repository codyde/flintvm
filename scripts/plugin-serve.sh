#!/bin/sh
# Serve tests/fixtures/plugins over loopback HTTPS for manual testing; prints
# the FLINTVM_PLUGIN_* environment to use and exits after --timeout (300 s).
#   scripts/plugin-serve.sh [--timeout SECS] [DIR]
set -eu
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
exec cargo run --quiet --manifest-path "$ROOT/Cargo.toml" -p flintvm-plugin \
  --features fixtures --example serve -- "$@"
