#!/usr/bin/env bash
# Reproducible arm64 Linux Image for flint guests.
#
#   ./build.sh                 # download, verify, configure, build
#   JOBS=8 ./build.sh          # more parallelism
#   WORK=/path ./build.sh      # reuse a kernel source/tarball cache
#   OUT=/path ./build.sh       # where the Image lands
#
# Needs: bash, curl, tar, xz, make, clang/lld/llvm, flex, bison, bc,
# libssl-dev, libelf-dev, cpio. On Debian/Ubuntu:
#   apt-get install -y build-essential clang lld llvm flex bison bc \
#       libssl-dev libelf-dev cpio xz-utils curl
#
# The output is an uncompressed arm64 Image, all drivers built in (no modules),
# ready for `flintvm-vmm <kernel> <disk>`.

set -euo pipefail

here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
# shellcheck source=kernel.env
. "$here/kernel.env"

JOBS=${JOBS:-$(nproc)}
# `LLVM=1` uses the tools on PATH; `LLVM=-18` selects clang-18/lld-18/llvm-*-18,
# which is how the release workflow pins the reference toolchain.
LLVM=${LLVM:-1}
WORK=${WORK:-$here/build}
OUT=${OUT:-$here/out}
TARBALL="$WORK/linux-$KERNEL_VERSION.tar.xz"
SRC="$WORK/linux-$KERNEL_VERSION"
ASSET="$OUT/$KERNEL_ASSET"

mkdir -p "$WORK" "$OUT"

if [ ! -f "$TARBALL" ]; then
    echo "==> downloading $KERNEL_URL"
    curl -fL --retry 3 --connect-timeout 20 -o "$TARBALL.part" "$KERNEL_URL"
    mv "$TARBALL.part" "$TARBALL"
fi
echo "==> verifying sha256"
echo "$KERNEL_SHA256  $TARBALL" | sha256sum -c -

if [ ! -d "$SRC" ]; then
    echo "==> extracting"
    tar -C "$WORK" -xf "$TARBALL"
fi

echo "==> configuring linux-$KERNEL_VERSION (arm64, LLVM=$LLVM)"
cp "$here/config-flint-aarch64" "$SRC/.config"
# Kbuild assigns RUSTC = rustc unconditionally (the environment is ignored),
# so a host rustc leaks into CONFIG_RUSTC_VERSION / CONFIG_RUSTC_HAS_* probes,
# and with CONFIG_IKCONFIG those changes alter the Image. Pass the override on
# the make command line so the build does not depend on whether rustc exists.
RUST_OFF=(RUSTC=/bin/false HOSTRUSTC=/bin/false)
make -C "$SRC" ARCH=arm64 LLVM="$LLVM" "${RUST_OFF[@]}" olddefconfig >/dev/null

# The checked-in config is the resolved, dependency-correct one. A new compiler
# legitimately changes probes such as CONFIG_CLANG_VERSION or RUSTC_HAS_*; those
# are not guest features. Filter only toolchain-derived symbols so a real
# feature change (missing NFT_MASQ, overlayfs, ...) still fails the build.
raw=$("$SRC/scripts/diffconfig" "$here/config-flint-aarch64" "$SRC/.config")
if [ -n "$raw" ]; then
    drift=$(printf '%s\n' "$raw" | awk -f "$here/filter-drift.awk")
else
    drift=
fi
if [ -n "$drift" ]; then
    echo "config drifted from images/kernel/config-flint-aarch64:" >&2
    echo "$drift" >&2
    exit 1
fi
if [ -n "$raw" ]; then
    echo "==> ignoring toolchain-derived config differences:"
    printf '%s\n' "$raw" | sed 's/^/    /'
fi
if ! grep -qx '# CONFIG_MODULES is not set' "$SRC/.config"; then
    echo "refusing to build: CONFIG_MODULES is enabled (guest must be module-free)" >&2
    exit 1
fi

echo "==> building Image with $JOBS jobs"
# Pin every input that otherwise varies between builds. In particular,
# `.version` auto-increments the `#N SMP` string on every make invocation, so
# without KBUILD_BUILD_VERSION a rebuild in the same tree changes the Image.
export KBUILD_BUILD_TIMESTAMP="2024-01-01 00:00:00 UTC"
export KBUILD_BUILD_USER=flint
export KBUILD_BUILD_HOST=flint
export KBUILD_BUILD_VERSION=1
export SOURCE_DATE_EPOCH=1704067200
make -C "$SRC" ARCH=arm64 LLVM="$LLVM" "${RUST_OFF[@]}" -j"$JOBS" Image

cp "$SRC/arch/arm64/boot/Image" "$ASSET.part"
mv "$ASSET.part" "$ASSET"

echo
echo "==> built $ASSET"
ls -l "$ASSET"
sha256sum "$ASSET"
got=$(sha256sum "$ASSET" | awk '{print $1}')
if [ -n "${KERNEL_IMAGE_SHA256:-}" ]; then
    if [ "$got" = "$KERNEL_IMAGE_SHA256" ]; then
        echo "==> matches the reference image sha256"
    else
        echo "==> note: sha256 differs from the reference build (toolchain variation)"
        echo "    reference: $KERNEL_IMAGE_SHA256"
        echo "    built:     $got"
        echo "    Update images/kernel/kernel.env and flint-image's KERNEL_SHA256 when publishing."
    fi
fi
echo "version: $(make -s -C "$SRC" ARCH=arm64 LLVM="$LLVM" kernelrelease)"
