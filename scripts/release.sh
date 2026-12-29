#!/bin/bash
# Build a flintvm release tarball for Apple silicon macOS.
#
#   scripts/release.sh --kernel ~/flint/assets/vmlinux
#   scripts/release.sh --kernel /path/to/Image --version 0.4.1
#
# Produces dist/flintvm-<version>-darwin-arm64.tar.gz with:
#
#   flintvm-<version>-darwin-arm64/
#     bin/{flintvm,flintvmd,flintvm-vmm}
#     bin/{flint,flintd,flint-vmm}    0.1 compatibility (shim, symlinks; removed in 0.3)
#     share/flintvm/{vmlinux,flint-agent,Flintfile,presets.json}
#     share/flintvm/{mke2fs,debugfs,mke2fs.conf,e2fsprogs-NOTICE,e2fsprogs-*.tar.xz,build-e2fsprogs.sh}
#     LICENSE  NOTICE  README.md
#
# and dist/flintvm-<version>-darwin-arm64.tar.gz.sha256. It does not tag, push or
# publish anything; attach the tarball to the GitHub release yourself.
#
# The kernel is a prebuilt, uncompressed arm64 Linux `Image` (Linux 6.1 in the
# testbed). The guest agent is cross-compiled here for aarch64-unknown-linux-musl
# and must be statically linked.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

OUT="$ROOT/dist"
KERNEL="${FLINTVM_KERNEL:-${FLINT_KERNEL:-}}"
VERSION="${VERSION:-}"
JOBS="${JOBS:-}"
ALLOW_ANY_KERNEL=0
SIGN_IDENTITY="${FLINTVM_SIGN_IDENTITY:-}"
ADHOC=0

usage() {
  sed -n '2,21p' "$0" | sed 's/^# \{0,1\}//'
  cat <<'EOF'

Options:
  --kernel PATH        arm64 Linux Image to ship (default: $FLINTVM_KERNEL, then
                       ~/flint/assets/vmlinux, then dist/vmlinux)
  --version VERSION    release version, e.g. 0.4.1 (default: VERSION env, the
                       nearest git tag, the workspace Cargo version, 0.4.1)
  --out DIR            output directory (default: dist)
  --jobs N             cargo build parallelism (default: cargo's choice)
  --allow-any-kernel   skip the arm64 Image magic check (not recommended)
  --sign-identity NAME codesigning identity for every Mach-O in the tarball
                       (default: $FLINTVM_SIGN_IDENTITY, else this Mac's only
                       "Developer ID Application" identity). Signed with the
                       hardened runtime, a secure timestamp and stable
                       identifiers (org.flintvm.<name>), so Keychain items
                       stay readable across releases without prompts.
  --adhoc              ad-hoc signatures instead (local testing only: every
                       build is a new app to Keychain access lists)
  -h, --help           this help
EOF
}

die() { echo "release: $*" >&2; exit 1; }
note() { echo "==> $*"; }

while [ $# -gt 0 ]; do
  case "$1" in
    --kernel) KERNEL="${2:?--kernel needs a path}"; shift 2 ;;
    --kernel=*) KERNEL="${1#*=}"; shift ;;
    --version) VERSION="${2:?--version needs a value}"; shift 2 ;;
    --version=*) VERSION="${1#*=}"; shift ;;
    --out) OUT="${2:?--out needs a directory}"; shift 2 ;;
    --out=*) OUT="${1#*=}"; shift ;;
    --jobs) JOBS="${2:?--jobs needs a number}"; shift 2 ;;
    --jobs=*) JOBS="${1#*=}"; shift ;;
    --allow-any-kernel) ALLOW_ANY_KERNEL=1; shift ;;
    --sign-identity) SIGN_IDENTITY="${2:?--sign-identity needs a name}"; shift 2 ;;
    --sign-identity=*) SIGN_IDENTITY="${1#*=}"; shift ;;
    --adhoc) ADHOC=1; shift ;;
    -h|--help) usage; exit 0 ;;
    *) die "unknown argument: $1 (try --help)" ;;
  esac
done

# --- host checks -----------------------------------------------------------

[ "$(uname -s)" = Darwin ] || die "release tarballs are built on macOS (this is $(uname -s))"
[ "$(uname -m)" = arm64 ] || die "release tarballs are built on Apple silicon (this is $(uname -m))"
MACOS="$(sw_vers -productVersion)"
MACOS_MAJOR="${MACOS%%.*}"
[ "$MACOS_MAJOR" -ge 15 ] || die "macOS 15 or newer is required (this is $MACOS)"

for tool in cargo codesign shasum tar install; do
  command -v "$tool" >/dev/null || die "$tool not found on PATH"
done

# --- signing identity ------------------------------------------------------

if [ "$ADHOC" -eq 1 ]; then
  [ -z "$SIGN_IDENTITY" ] || die "--adhoc and --sign-identity are mutually exclusive"
  SIGN_IDENTITY="-"
elif [ -z "$SIGN_IDENTITY" ]; then
  IDS="$(security find-identity -v -p codesigning 2>/dev/null | sed -n 's/.*"\(Developer ID Application: .*\)"$/\1/p' | sort -u)"
  case "$(printf '%s\n' "$IDS" | grep -c .)" in
    1) SIGN_IDENTITY="$IDS" ;;
    0) die "no \"Developer ID Application\" signing identity in this Mac's keychain
       hint: pass --sign-identity NAME, or --adhoc for a local test build (Keychain items then prompt after every upgrade)" ;;
    *) die "several Developer ID identities; pick one with --sign-identity:
$IDS" ;;
  esac
fi
if [ "$SIGN_IDENTITY" != "-" ]; then
  security find-identity -v -p codesigning 2>/dev/null | grep -qF "\"$SIGN_IDENTITY\"" \
    || die "codesigning identity not found in this Mac's keychain: $SIGN_IDENTITY"
fi

# --- version ---------------------------------------------------------------

if [ -z "$VERSION" ]; then
  VERSION="$(git -C "$ROOT" describe --tags --abbrev=0 2>/dev/null | sed 's/^v//' || true)"
fi
if [ -z "$VERSION" ]; then
  VERSION="$(sed -n '/^\[workspace.package\]/,/^\[/s/^version *= *"\([^"]*\)".*/\1/p' Cargo.toml | head -1)"
fi
if [ -z "$VERSION" ]; then
  VERSION="$(sed -n '/^\[package\]/,/^\[/s/^version *= *"\([^"]*\)".*/\1/p' Cargo.toml | head -1)"
fi
VERSION="${VERSION:-0.4.1}"
VERSION="${VERSION#v}"
case "$VERSION" in
  *[!0-9A-Za-z.+-]*) die "version $VERSION contains characters that are not safe in a filename" ;;
esac
GIT_DESC="$(git -C "$ROOT" describe --always --dirty 2>/dev/null || echo unknown)"
NAME="flintvm-$VERSION-darwin-arm64"

# --- kernel ----------------------------------------------------------------

if [ -z "$KERNEL" ]; then
  for candidate in "$HOME/flint/assets/vmlinux" "$ROOT/dist/vmlinux"; do
    if [ -f "$candidate" ]; then KERNEL="$candidate"; break; fi
  done
fi
[ -n "$KERNEL" ] || die "no kernel given: pass --kernel /path/to/arm64/Image (or set FLINTVM_KERNEL)"
[ -f "$KERNEL" ] || die "kernel not found: $KERNEL"
KERNEL_SIZE="$(stat -f%z "$KERNEL")"
[ "$KERNEL_SIZE" -gt 1048576 ] || die "kernel $KERNEL is only $KERNEL_SIZE bytes; that is not a Linux Image"
MAGIC="$(od -An -tx1 -j 56 -N 4 "$KERNEL" | tr -d ' \n')"
if [ "$MAGIC" != "41524d64" ] && [ "$ALLOW_ANY_KERNEL" -ne 1 ]; then
  die "kernel $KERNEL does not look like an uncompressed arm64 Linux Image (expected 'ARM\\x64' at offset 56, got $MAGIC)
       hint: use the uncompressed Image, not vmlinuz/Image.gz (gunzip it first), or pass --allow-any-kernel"
fi

# --- build -----------------------------------------------------------------

BUILD_ARGS=(--release)
[ -n "$JOBS" ] && BUILD_ARGS+=(-j "$JOBS")

# The built-in plugin index key must be real (not the placeholder) in a
# release; this test only runs in release builds.
note "checking the built-in plugin index key"
cargo test "${BUILD_ARGS[@]}" --locked -p flintvm-plugin --lib index_key -- --include-ignored >/dev/null 2>&1 ||
  die "the built-in plugin index key is missing or invalid (crates/flintvm-plugin/src/index_key.rs DEFAULT_INDEX_PUBKEY)
       hint: cargo test --release -p flintvm-plugin --lib index_key"

note "building flintvm, flintvmd and flintvm-vmm ($VERSION)"
cargo build "${BUILD_ARGS[@]}" -p flint -p flintd -p flint-vmm-bin

for bin in flintvm flintvmd flintvm-vmm; do
  [ -x "target/release/$bin" ] || die "target/release/$bin is missing after the build"
done

note "building flint-agent (reproducible, aarch64-unknown-linux-musl)"
[ -d crates/flint-agent ] || die "crates/flint-agent is missing; the agent crate must be in this tree"
command -v rustup >/dev/null && ! rustup target list --installed 2>/dev/null | grep -qx aarch64-unknown-linux-musl && \
  die "the aarch64-unknown-linux-musl target is not installed
       fix: rustup target add aarch64-unknown-linux-musl"
AGENT_SCRIPT=crates/flint-agent/scripts/build-agent.sh
[ -x "$AGENT_SCRIPT" ] || die "crates/flint-agent/scripts/build-agent.sh is missing"
if [ -n "$JOBS" ]; then
  OUT_DIR="$ROOT/dist" "$AGENT_SCRIPT" -j "$JOBS"
else
  OUT_DIR="$ROOT/dist" "$AGENT_SCRIPT"
fi
AGENT="$ROOT/dist/flint-agent-aarch64"
[ -x "$AGENT" ] || die "guest agent was not built at $AGENT"
if command -v file >/dev/null; then
  AGENT_DESC="$(file -b "$AGENT")"
  case "$AGENT_DESC" in
    *"ELF 64-bit"*aarch64*|*"ELF 64-bit"*ARM*) ;;
    *) die "guest agent is not an aarch64 ELF: $AGENT_DESC" ;;
  esac
  case "$AGENT_DESC" in
    *"statically linked"*|*"static-pie linked"*) ;;
    *) note "warning: guest agent does not look statically linked: $AGENT_DESC" ;;
  esac
fi

# --- stage -----------------------------------------------------------------

STAGE="$OUT/$NAME"
note "staging $STAGE"
rm -rf "$STAGE"
mkdir -p "$STAGE/bin" "$STAGE/share/flintvm"
install -m 0755 target/release/flintvm "$STAGE/bin/flintvm"
# Plugin test seams (fake launchd, crash injection, plain-http login) live
# behind the dev-only `plugin-test-hooks` feature; never ship them.
if LC_ALL=C grep -a -q -e FLINTVM_PLUGIN_CRASH_AT -e FLINTVM_PLUGIN_TEST_ "$STAGE/bin/flintvm"; then
  die "flintvm was built with plugin test hooks; rebuild without --features plugin-test-hooks"
fi
install -m 0755 target/release/flintvmd "$STAGE/bin/flintvmd"
install -m 0755 target/release/flintvm-vmm "$STAGE/bin/flintvm-vmm"
# 0.1 names, for one minor release: `flint` prints a note and runs flintvm;
# flintd and flint-vmm are plain symlinks so integrations keep working.
[ -f packaging/shims/flint ] || die "packaging/shims/flint is missing"
install -m 0755 packaging/shims/flint "$STAGE/bin/flint"
ln -s flintvmd "$STAGE/bin/flintd"
ln -s flintvm-vmm "$STAGE/bin/flint-vmm"
install -m 0644 "$KERNEL" "$STAGE/share/flintvm/vmlinux"
install -m 0755 "$AGENT" "$STAGE/share/flintvm/flint-agent"
# Runtime data files found at <exe>/../share/flintvm (embedded fallbacks exist,
# but the installed layout ships the editable copies).
[ -f images/agent/Flintfile ] || die "images/agent/Flintfile is missing"
[ -f crates/flint-net/presets.json ] || die "crates/flint-net/presets.json is missing"
install -m 0644 images/agent/Flintfile "$STAGE/share/flintvm/Flintfile"
install -m 0644 crates/flint-net/presets.json "$STAGE/share/flintvm/presets.json"
install -m 0644 LICENSE NOTICE README.md THIRD_PARTY.md "$STAGE/"
mkdir -p "$STAGE/third_party"
cp -R third_party/licenses "$STAGE/third_party/"
install -m 0644 third_party/dependency-licenses.tsv "$STAGE/third_party/"
note "building standalone ext4 tools and including corresponding source"
JOBS="${JOBS:-3}" bash scripts/build-e2fsprogs.sh "$STAGE/share/flintvm"

# --- corresponding source: attribution + GPL artifacts ---------------------

note "checking attribution notices and corresponding-source artifacts"
[ -x scripts/check-attribution.sh ] || die "scripts/check-attribution.sh is missing"
scripts/check-attribution.sh

E2FS_VERSION="$(sed -n 's/^version=//p' scripts/build-e2fsprogs.sh | head -1)"
E2FS_SHA="$(sed -n 's/^sha=//p' scripts/build-e2fsprogs.sh | head -1)"
[ -n "$E2FS_VERSION" ] && [ -n "$E2FS_SHA" ] || die "cannot read the pinned e2fsprogs version/sha from scripts/build-e2fsprogs.sh"
for f in "e2fsprogs-$E2FS_VERSION.tar.xz" e2fsprogs-NOTICE build-e2fsprogs.sh mke2fs.conf; do
  [ -f "$STAGE/share/flintvm/$f" ] || die "corresponding-source artifact missing: share/flintvm/$f (refusing to release)"
done
echo "$E2FS_SHA  $STAGE/share/flintvm/e2fsprogs-$E2FS_VERSION.tar.xz" | shasum -a 256 -c - >/dev/null \
  || die "e2fsprogs source archive does not match the pinned sha256"

# Guest kernel corresponding source: full tarball+build recipe and the
# metadata/written-offer bundle. Build them if this tree has not already.
KERNEL_VERSION="$(sed -n 's/^KERNEL_VERSION=//p' images/kernel/kernel.env | head -1)"
[ -n "$KERNEL_VERSION" ] || die "cannot read KERNEL_VERSION from images/kernel/kernel.env"
KERNEL_OUT="$ROOT/images/kernel/out"
KERNEL_SOURCE="$KERNEL_OUT/flint-kernel-$KERNEL_VERSION-source.tar.xz"
KERNEL_META="$KERNEL_OUT/flint-kernel-$KERNEL_VERSION-source-metadata.tar.xz"
if [ ! -f "$KERNEL_SOURCE" ] || [ ! -f "$KERNEL_META" ]; then
  note "building kernel corresponding-source bundles (Linux $KERNEL_VERSION)"
  ( cd images/kernel && ./source-bundle.sh && ./source-bundle.sh --metadata-only ) \
    || die "refusing to release: kernel source bundles could not be built"
fi
for f in "$KERNEL_SOURCE" "$KERNEL_META"; do
  [ -f "$f" ] || die "refusing to release without kernel corresponding-source artifact: $(basename "$f")"
done
tar -tJf "$KERNEL_SOURCE" | grep -q "flint-kernel-$KERNEL_VERSION-source/linux-$KERNEL_VERSION.tar.xz" \
  || die "kernel source bundle does not contain the Linux $KERNEL_VERSION tarball"
tar -tJf "$KERNEL_SOURCE" | grep -q "flint-kernel-$KERNEL_VERSION-source/COPYING.linux" \
  || die "kernel source bundle does not contain COPYING.linux (GPL-2.0 text)"
tar -tJf "$KERNEL_META" | grep -q "flint-kernel-$KERNEL_VERSION-source-metadata/UPSTREAM.txt" \
  || die "kernel metadata bundle does not contain UPSTREAM.txt"

# --- sign ------------------------------------------------------------------

[ -f flint.entitlements ] || die "flint.entitlements is missing"
# Every Mach-O we ship, helpers first. flintvm reads the Keychain (plugin
# credentials) and Keychain access lists trust it by its designated
# requirement: a stable identifier plus, for Developer ID, the team. Keep the
# identifiers fixed across releases.
sign() {
  local file=$1 id=$2; shift 2
  if [ "$SIGN_IDENTITY" = "-" ]; then
    codesign --force --sign - --identifier "$id" "$@" "$file"
  else
    codesign --force --sign "$SIGN_IDENTITY" --identifier "$id" --options runtime --timestamp "$@" "$file"
  fi || die "codesign failed on $file"
}
if [ "$SIGN_IDENTITY" = "-" ]; then
  note "codesigning ad hoc (--adhoc: not for release)"
else
  note "codesigning with $SIGN_IDENTITY (hardened runtime, secure timestamp)"
fi
for helper in mke2fs debugfs; do
  sign "$STAGE/share/flintvm/$helper" "org.flintvm.$helper"
done
sign "$STAGE/bin/flintvm-vmm" org.flintvm.flintvm-vmm --entitlements flint.entitlements
sign "$STAGE/bin/flintvmd" org.flintvm.flintvmd
sign "$STAGE/bin/flintvm" org.flintvm.flintvm

# Verify every signature (not just that codesign exited 0), the identity and
# the hypervisor entitlement.
TEAM=""
[ "$SIGN_IDENTITY" = "-" ] || TEAM="$(printf '%s' "$SIGN_IDENTITY" | sed -n 's/.*(\([A-Z0-9]*\))$/\1/p')"
for f in bin/flintvm bin/flintvmd bin/flintvm-vmm share/flintvm/mke2fs share/flintvm/debugfs; do
  codesign --verify --strict --verbose=2 "$STAGE/$f" 2>/dev/null || die "$f: signature does not verify"
  INFO="$(codesign -dv "$STAGE/$f" 2>&1)"
  if [ -n "$TEAM" ]; then
    printf '%s\n' "$INFO" | grep -qx "TeamIdentifier=$TEAM" || die "$f is not signed by team $TEAM"
    printf '%s\n' "$INFO" | grep -q "flags=.*runtime" || die "$f lacks the hardened runtime"
  fi
done
ENTITLEMENTS="$(codesign -d --entitlements - "$STAGE/bin/flintvm-vmm" 2>/dev/null || true)"
case "$ENTITLEMENTS" in
  *com.apple.security.hypervisor*) ;;
  *) die "signed flintvm-vmm has no com.apple.security.hypervisor entitlement" ;;
esac
note "flintvm designated requirement: $(codesign -d -r- "$STAGE/bin/flintvm" 2>&1 | sed -n 's/^designated => //p')"
ARCHS="$(lipo "$STAGE/bin/flintvm-vmm" -archs 2>/dev/null || true)"
case "$ARCHS" in
  *arm64*) ;;
  *) die "flintvm-vmm is not an arm64 binary (lipo says: ${ARCHS:-unknown})" ;;
esac
[ -L "$STAGE/bin/flintd" ] && [ -L "$STAGE/bin/flint-vmm" ] || die "0.1 compatibility symlinks are missing"

# --- archive ---------------------------------------------------------------

TARBALL="$OUT/$NAME.tar.gz"
note "writing $TARBALL"
rm -f "$TARBALL" "$TARBALL.sha256"
# Strip macOS metadata: no AppleDouble ._ files, no .DS_Store, no xattrs or
# com.apple.* metadata PAX headers (LIBARCHIVE.xattr.*) in the archive.
COPYFILE_DISABLE=1 tar --no-xattrs --no-mac-metadata \
  --exclude '._*' --exclude '.DS_Store' \
  -czf "$TARBALL" -C "$OUT" "$NAME"
(
  cd "$OUT"
  shasum -a 256 "$NAME.tar.gz" > "$NAME.tar.gz.sha256"
)
SHA="$(cut -d' ' -f1 "$TARBALL.sha256")"
note "verifying the archive carries no macOS metadata"
if tar -tzf "$TARBALL" | grep -Eq '(^|/)\._|(^|/)\.DS_Store'; then
  die "release tarball contains AppleDouble/._ or .DS_Store entries"
fi
if gzip -dc "$TARBALL" | LC_ALL=C grep -a -E 'LIBARCHIVE\.xattr|com\.apple\.(provenance|quarantine|metadata)' >/dev/null; then
  die "release tarball contains macOS xattr/metadata headers (LIBARCHIVE.xattr/com.apple.*)"
fi

# --- corresponding-source assets beside the tarball -----------------------

note "staging corresponding-source assets next to the tarball"
KERNEL_SOURCE_NAME="$(basename "$KERNEL_SOURCE")"
KERNEL_META_NAME="$(basename "$KERNEL_META")"
E2FS_SOURCE_NAME="e2fsprogs-$E2FS_VERSION.tar.xz"
cp "$KERNEL_SOURCE" "$OUT/$KERNEL_SOURCE_NAME"
cp "$KERNEL_META" "$OUT/$KERNEL_META_NAME"
cp "$STAGE/share/flintvm/$E2FS_SOURCE_NAME" "$OUT/$E2FS_SOURCE_NAME"
cp "$STAGE/share/flintvm/e2fsprogs-NOTICE" "$OUT/e2fsprogs-NOTICE"
( cd "$OUT" && for f in "$KERNEL_SOURCE_NAME" "$KERNEL_META_NAME" "$E2FS_SOURCE_NAME"; do
    shasum -a 256 "$f" > "$f.sha256"
  done )
( cd "$OUT" && shasum -a 256 -c "$KERNEL_SOURCE_NAME.sha256" "$KERNEL_META_NAME.sha256" "$E2FS_SOURCE_NAME.sha256" >/dev/null ) \
  || die "corresponding-source checksum verification failed"
for f in "$KERNEL_SOURCE_NAME" "$KERNEL_META_NAME" "$E2FS_SOURCE_NAME" "$E2FS_SOURCE_NAME.sha256" e2fsprogs-NOTICE; do
  [ -s "$OUT/$f" ] || die "refusing to release: $OUT/$f is missing"
done

# Release notes: generate from the template when absent, otherwise require
# that the notes link the corresponding-source artifacts.
NOTES_TEMPLATE="$ROOT/packaging/RELEASE_NOTES.template.md"
NOTES="$OUT/RELEASE_NOTES.md"
if [ ! -f "$NOTES" ]; then
  [ -f "$NOTES_TEMPLATE" ] || die "packaging/RELEASE_NOTES.template.md is missing"
  sed -e "s/@VERSION@/$VERSION/g" \
      -e "s/@TARBALL@/$NAME.tar.gz/g" \
      -e "s/@SHA256@/$SHA/g" \
      -e "s/@KERNEL_VERSION@/$KERNEL_VERSION/g" \
      -e "s/@KERNEL_SOURCE@/$KERNEL_SOURCE_NAME/g" \
      -e "s/@KERNEL_META@/$KERNEL_META_NAME/g" \
      -e "s/@E2FS_VERSION@/$E2FS_VERSION/g" \
      -e "s/@E2FS_SOURCE@/$E2FS_SOURCE_NAME/g" \
      "$NOTES_TEMPLATE" > "$NOTES"
  note "wrote $NOTES from packaging/RELEASE_NOTES.template.md"
fi
for ref in "$KERNEL_SOURCE_NAME" "$KERNEL_META_NAME" "$E2FS_SOURCE_NAME" "e2fsprogs-NOTICE"; do
  grep -q "$ref" "$NOTES" || die "RELEASE_NOTES.md does not link the corresponding-source artifact $ref (refusing to release)"
done

# --- report ----------------------------------------------------------------

SIZE="$(stat -f%z "$TARBALL")"
KERNEL_SHA="$(cut -d' ' -f1 "$OUT/$KERNEL_SOURCE_NAME.sha256")"
KERNEL_META_SHA="$(cut -d' ' -f1 "$OUT/$KERNEL_META_NAME.sha256")"
E2FS_SOURCE_SHA="$(cut -d' ' -f1 "$OUT/$E2FS_SOURCE_NAME.sha256")"
echo
echo "flintvm $VERSION ($GIT_DESC)"
echo "  tarball  $TARBALL"
echo "  sha256   $SHA"
echo "  size     $((SIZE / 1024)) KiB"
echo "  kernel   $KERNEL ($((KERNEL_SIZE / 1024)) KiB); source $KERNEL_SOURCE_NAME ($KERNEL_SHA)"
echo "  meta     $KERNEL_META_NAME ($KERNEL_META_SHA)"
echo "  e2fsprogs source $E2FS_SOURCE_NAME ($E2FS_SOURCE_SHA)"
echo
echo "Contents:"
tar -tzf "$TARBALL" | sed 's/^/  /'
echo
echo "Release assets in $OUT (upload ALL of them; sources are required):"
for f in "$NAME.tar.gz" "$NAME.tar.gz.sha256" "$KERNEL_SOURCE_NAME" "$KERNEL_SOURCE_NAME.sha256" \
         "$KERNEL_META_NAME" "$KERNEL_META_NAME.sha256" "$E2FS_SOURCE_NAME" "$E2FS_SOURCE_NAME.sha256" \
         e2fsprogs-NOTICE RELEASE_NOTES.md; do
  echo "  $OUT/$f"
done
echo
echo "GitHub release:"
echo "  gh release upload v$VERSION \\"
for f in "$TARBALL" "$TARBALL.sha256" "$OUT/$KERNEL_SOURCE_NAME" "$OUT/$KERNEL_SOURCE_NAME.sha256" \
         "$OUT/$KERNEL_META_NAME" "$OUT/$KERNEL_META_NAME.sha256" \
         "$OUT/$E2FS_SOURCE_NAME" "$OUT/$E2FS_SOURCE_NAME.sha256" "$OUT/e2fsprogs-NOTICE" "$NOTES"; do
  echo "    \"$f\" \\"
done | sed '$ s/ \\$//'
echo
echo "Self-hosted distribution: upload the same files plus install.sh to dist/v$VERSION/ so"
echo "every channel carries the GPL corresponding source"
echo "  https://flintvm.buildwithcode.io/dist/v$VERSION/"
