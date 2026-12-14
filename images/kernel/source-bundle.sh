#!/usr/bin/env bash
# Assemble the GPL-2.0 corresponding-source bundle for a flint kernel release.
#
#   ./source-bundle.sh                  # tarball + build recipe (~148 MiB)
#   ./source-bundle.sh --metadata-only  # URL + sha + build recipe (source offer)
#   OUT=/path ./source-bundle.sh        # output directory (default ./out)
#   KERNEL_TARBALL=/cached.tar.xz ...   # reuse a downloaded tarball
#
# The full bundle lets someone rebuild the shipped Image offline; the metadata
# bundle satisfies a written offer by pinning the exact upstream URL and hash.

set -euo pipefail

here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
# shellcheck source=kernel.env
. "$here/kernel.env"

MODE=full
case "${1:-}" in
    --metadata-only) MODE=metadata ;;
    "") ;;
    *) echo "usage: $0 [--metadata-only]" >&2; exit 2 ;;
esac

OUT=${OUT:-$here/out}
TARBALL=${KERNEL_TARBALL:-$OUT/linux-$KERNEL_VERSION.tar.xz}
NAME="flint-kernel-$KERNEL_VERSION-source"
[ "$MODE" = metadata ] && NAME="$NAME-metadata"
STAGE="$OUT/$NAME"
BUNDLE="$OUT/$NAME.tar.xz"

mkdir -p "$OUT"
rm -rf "$STAGE"
mkdir -p "$STAGE"

cp "$here/SOURCE.md" "$here/README.md" "$here/kernel.env" \
   "$here/config-flint-aarch64" "$here/build.sh" "$here/filter-drift.awk" \
   "$here/test-drift-filter.sh" "$here/bench.py" "$STAGE/"
chmod +x "$STAGE/build.sh" "$STAGE/test-drift-filter.sh" "$STAGE/bench.py"

if [ "$MODE" = full ]; then
    if [ ! -f "$TARBALL" ]; then
        echo "==> downloading $KERNEL_URL"
        mkdir -p "$(dirname "$TARBALL")"
        curl -fL --retry 3 --connect-timeout 20 -o "$TARBALL.part" "$KERNEL_URL"
        mv "$TARBALL.part" "$TARBALL"
    fi
    echo "==> verifying tarball"
    echo "$KERNEL_SHA256  $TARBALL" | sha256sum -c -
    cp "$TARBALL" "$STAGE/"
else
    cat >"$STAGE/UPSTREAM.txt" <<EOF
Linux $KERNEL_VERSION corresponding source
URL:    $KERNEL_URL
sha256: $KERNEL_SHA256
Build:  WORK=\$PWD OUT=out ./build.sh  (after downloading the tarball to work/)
EOF
fi

# A plain manifest makes the bundle self-describing even before extraction.
cat >"$STAGE/BUNDLE.txt" <<EOF
flint guest kernel source bundle
kernel:      $KERNEL_VERSION
image asset: $KERNEL_ASSET
image sha256: $KERNEL_IMAGE_SHA256
mode:        $MODE
built with:  make ARCH=arm64 LLVM=1 Image (clang/LLD 18.1.3)
license:     GPL-2.0 (kernel), Apache-2.0 (scripts/config)
EOF

tar -C "$OUT" -cJf "$BUNDLE" "$NAME"
( cd "$OUT" && sha256sum "$(basename "$BUNDLE")" )
ls -l "$BUNDLE"
echo "==> wrote $BUNDLE"
