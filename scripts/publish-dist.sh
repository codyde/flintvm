#!/usr/bin/env bash
# Publish a verified release directory to the self-hosted distribution.
#
#   scripts/publish-dist.sh VERSION DIR
#
# DIR holds the release files (tarball, source bundles, .sha256 files,
# RELEASE_NOTES.md, install.sh). Every file is uploaded to
# /srv/site/dist/vVERSION/ on the `flint-feed` box with retries; `latest` and
# the top-level install.sh switch only after the server has every file and
# `sha256sum -c --strict` passes for all of them.
set -euo pipefail

VERSION="${1:?usage: publish-dist.sh VERSION DIR}"
DIR="${2:?usage: publish-dist.sh VERSION DIR}"
BOX="${FLINT_DIST_BOX:-flint-feed}"
REMOTE="/srv/site/dist/v$VERSION"

die() { echo "publish-dist: $*" >&2; exit 1; }
cd "$DIR" || die "no such directory: $DIR"
[ -f "flintvm-$VERSION-darwin-arm64.tar.gz" ] || die "no flintvm-$VERSION tarball in $DIR"
[ -f install.sh ] || die "install.sh missing from $DIR"
[ -f RELEASE_NOTES.md ] || die "RELEASE_NOTES.md missing from $DIR"
sha256sum -c --strict --quiet ./*.sha256 || die "local checksums do not verify"

files=()
for f in *; do [ -f "$f" ] && files+=("$f"); done

hatchway ssh "$BOX" "mkdir -p '$REMOTE'"
for f in "${files[@]}"; do
  ok=0
  for attempt in 1 2 3 4 5; do
    if hatchway cp "$f" "$BOX:$REMOTE/$f" >/dev/null 2>&1; then ok=1; break; fi
    echo "publish-dist: upload of $f failed (attempt $attempt); retrying" >&2
    sleep $((attempt * 5))
  done
  [ "$ok" = 1 ] || die "could not upload $f; latest NOT switched"
done

# The server must hold exactly what we uploaded, and every checksum must pass,
# before anything users fetch changes.
want=${#files[@]}
hatchway ssh "$BOX" "cd '$REMOTE' && n=\$(ls -1 | wc -l) && [ \"\$n\" -ge $want ] && sha256sum -c --strict --quiet ./*.sha256" \
  || die "server-side verification failed; latest NOT switched"

hatchway ssh "$BOX" "cp /srv/site/install.sh /srv/site/dist/install-previous.sh.bak 2>/dev/null || true; cp '$REMOTE/install.sh' /srv/site/install.sh && printf '%s\n' '$VERSION' > /srv/site/dist/latest"
echo "publish-dist: v$VERSION published (${want} files verified); latest -> $VERSION"
