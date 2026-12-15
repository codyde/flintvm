#!/bin/bash
# Rebuild from the release: bash share/flint/build-e2fsprogs.sh /tmp/output
# Needs Apple silicon, macOS Command Line Tools and the adjacent source archive
# (downloaded and verified if not present). No host e2fsprogs or Homebrew.
set -euo pipefail
export PATH=/usr/bin:/bin:/usr/sbin:/sbin MACOSX_DEPLOYMENT_TARGET=15.0
version=1.47.3
archive=e2fsprogs-$version.tar.xz
sha=857e6ef800feaa2bb4578fbc810214be5d3c88b072ea53c5384733a965737329
script="$(cd "$(dirname "$0")" && pwd)/$(basename "$0")"
mkdir -p "${1:?usage: build-e2fsprogs.sh OUTPUT_DIR}"
out="$(cd "$1" && pwd)"
work="$(mktemp -d "${TMPDIR:-/tmp}/flint-e2fs.XXXXXX")"
trap 'rm -rf "$work"' EXIT
cd "$work"
if [ -f "$(dirname "$script")/$archive" ]; then
  cp "$(dirname "$script")/$archive" .
else
  curl -fsSL --proto '=https' --retry 3 --max-time 180 \
    "https://mirrors.edge.kernel.org/pub/linux/kernel/people/tytso/e2fsprogs/v$version/$archive" -o "$archive"
fi
echo "$sha  $archive" | shasum -a 256 -c -
tar xf "$archive"
cd "e2fsprogs-$version"
./configure --enable-libuuid --enable-libblkid --disable-nls --disable-fuse2fs \
  --without-libarchive --disable-uuidd --sysconfdir=/etc
make -j "${JOBS:-3}" libs
make -C misc -j "${JOBS:-3}" mke2fs
make -C debugfs -j "${JOBS:-3}" debugfs
for tool in misc/mke2fs debugfs/debugfs; do
  # Older lipo (Xcode 16.x) requires the input file before the command.
  lipo "$tool" -verify_arch arm64
  otool -L "$tool" | awk 'NR>1 && $1 != "/usr/lib/libSystem.B.dylib" {print; exit 1}'
  codesign --verify "$tool"
  install -m 0755 "$tool" "$out/"
done
install -m 0644 misc/mke2fs.conf.in "$out/mke2fs.conf"
install -m 0644 NOTICE "$out/e2fsprogs-NOTICE"
install -m 0644 "../$archive" "$script" "$out/"
