#!/bin/sh
# Generate minisign keys, sign plugin manifests and indexes, hash artifacts
# and check a manifest before publishing. See docs/plugins.md.
#   scripts/plugin-sign.sh keygen "$tmp/acme"     # throwaway; never commit secret keys
#   scripts/plugin-sign.sh hash dist/acme-agent
#   scripts/plugin-sign.sh check plugin.toml
#   scripts/plugin-sign.sh sign "$tmp/acme.key" plugin.toml
#   scripts/plugin-sign.sh verify "$tmp/acme.pub" plugin.toml
set -eu
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
exec cargo run --quiet --manifest-path "$ROOT/Cargo.toml" -p flintvm-plugin \
  --features fixtures --example sign -- "$@"
