#!/bin/sh
# Deprecated for publishing: use the CLI, which keeps your key in the login
# Keychain and needs no key-generation step (docs/plugins.md):
#   flintvm plugin sign plugin.toml                 # creates the key on first use
#   flintvm plugin index add NAME URL --index index.toml
#   flintvm plugin sign --print-public-key --publisher ID
#
# What remains here are test helpers (throwaway keys, hashes, TLS):
#   scripts/plugin-sign.sh keygen "$tmp/acme"     # throwaway; never commit secret keys
#   scripts/plugin-sign.sh hash dist/acme-agent
#   scripts/plugin-sign.sh check plugin.toml
#   scripts/plugin-sign.sh tls "$tmp/tls" localhost
set -eu
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
case "${1:-}" in
  keygen | sign | verify)
    echo "note: scripts/plugin-sign.sh $1 is for throwaway test keys; publishers use \`flintvm plugin sign\` (see docs/plugins.md)" >&2
    ;;
esac
exec cargo run --quiet --manifest-path "$ROOT/Cargo.toml" -p flintvm-plugin \
  --features fixtures --example sign -- "$@"
