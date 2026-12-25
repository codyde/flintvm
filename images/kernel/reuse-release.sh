#!/usr/bin/env bash
# Reuse the guest kernel of an earlier release instead of compiling it again.
#
#   images/kernel/reuse-release.sh        # exit 0: images/kernel/out is filled
#                                         # exit 1: nothing reusable, build it
#
# The kernel is a 25-40 minute build, and images/kernel did not change in the
# 12 releases from v0.3.0 to v0.3.11. Only a release whose images/kernel is
# identical to this commit's is considered. The Image must match the pinned
# KERNEL_IMAGE_SHA256 and the source bundles their published checksums, so a
# reused kernel is byte for byte what a verified build would have produced.
# Needs the tags (`fetch-depth: 0`), curl and sha256sum.
set -euo pipefail

here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
cd "$here/../.."
# shellcheck source=kernel.env
. "$here/kernel.env"
: "${KERNEL_IMAGE_SHA256:?no pinned Image to verify against}"

BASE=${FLINT_RELEASES_URL:-https://github.com/codyde/flintvm/releases/download}
OUT="$here/out"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

fetch() { curl -fsSL --retry 3 -o "$tmp/$2" "$BASE/$1/$2"; }

try() {
    local tag=$1 version=${1#v} name bundle
    name="flintvm-$version-darwin-arm64"
    fetch "$tag" "$name.tar.gz" || return 1
    tar -xzOf "$tmp/$name.tar.gz" "$name/share/flintvm/vmlinux" >"$tmp/$KERNEL_ASSET" || return 1
    if [ "$(sha256sum "$tmp/$KERNEL_ASSET" | awk '{print $1}')" != "$KERNEL_IMAGE_SHA256" ]; then
        echo "$tag: its kernel is not the pinned Image" >&2
        return 1
    fi
    for bundle in "flint-kernel-$KERNEL_VERSION-source.tar.xz" "flint-kernel-$KERNEL_VERSION-source-metadata.tar.xz"; do
        fetch "$tag" "$bundle" && fetch "$tag" "$bundle.sha256" || return 1
        (cd "$tmp" && sha256sum -c "$bundle.sha256") || return 1
    done
    mkdir -p "$OUT"
    mv "$tmp/$KERNEL_ASSET" "$tmp"/flint-kernel-*-source*.tar.xz "$OUT/"
}

tried=0
for tag in $(git tag --list 'v[0-9]*' --sort=-version:refname); do
    [ "$tag" != "${GITHUB_REF_NAME:-}" ] || continue
    git diff --quiet "$tag" HEAD -- images/kernel ':!images/kernel/reuse-release.sh' 2>/dev/null || continue
    if try "$tag"; then
        echo "==> reused the kernel of $tag ($KERNEL_IMAGE_SHA256)"
        exit 0
    fi
    tried=$((tried + 1))
    [ "$tried" -lt 3 ] || break
done
echo "==> no earlier release has this kernel" >&2
exit 1
