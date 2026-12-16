#!/bin/sh
# Install flintvm (formerly flint) on Apple silicon macOS — no sudo, no
# package manager.
#
#   curl -fsSL https://flint.hatchway.run/install.sh | sh
#   curl -fsSL https://flint.hatchway.run/install.sh | sh -s -- --version 0.3.7
#
# Installer for a local tarball (used by the release test):
#
#   FLINTVM_INSTALL_FROM=./dist/flintvm-0.3.7-darwin-arm64.tar.gz sh install.sh
#
# Environment (the FLINT_* names from flint 0.1 still work as a fallback):
#   FLINTVM_VERSION        version to install (default: the latest release)
#   FLINTVM_PREFIX         install prefix (default: ~/.flintvm; bin/ and share/flintvm/)
#   FLINTVM_INSTALL_FROM   local tarball path or URL instead of a release
#   FLINTVM_REPO           GitHub repository (default: codyde/flint)
#   FLINTVM_RELEASE_BASE   full release download base URL (overrides FLINTVM_REPO)
#   FLINTVM_DIST_URL       self-hosted distribution root serving `latest` and
#                          `v<version>/<tarball>[.sha256]` (default below); set it
#                          to `github` to use GitHub releases of FLINTVM_REPO instead
#   FLINTVM_ALLOW_UNVERIFIED=1  accept a tarball with no .sha256 (not recommended)
#   FLINTVM_NO_MODIFY_PATH=1   skip shell setup (automatic for ~/.flintvm only)
#
# What it does: checks macOS 15+ on arm64, downloads the tarball, verifies its
# sha256, installs into <prefix>/bin + <prefix>/share/flintvm, keeps
# flintvm-vmm's hypervisor entitlement (re-signing ad hoc if needed), moves a
# flint 0.1 store from ~/.flint to ~/.flintvm, points the PATH lines an older
# installer added for ~/.flint/bin at ~/.flintvm/bin, and prints next steps.
set -eu

# FLINTVM_<name>, else the 0.1 FLINT_<name> (with a note), else unset.
for _v in VERSION PREFIX INSTALL_FROM REPO RELEASE_BASE DIST_URL ALLOW_UNVERIFIED NO_MODIFY_PATH; do
  if eval "[ -z \"\${FLINTVM_$_v+x}\" ] && [ -n \"\${FLINT_$_v+x}\" ]"; then
    eval "FLINTVM_$_v=\"\$FLINT_$_v\""
    printf 'flintvm install: note: FLINT_%s is deprecated; use FLINTVM_%s\n' "$_v" "$_v" >&2
  fi
done

REPO="${FLINTVM_REPO:-codyde/flint}"
VERSION="${FLINTVM_VERSION:-}"
PREFIX="${FLINTVM_PREFIX:-$HOME/.flintvm}"
FROM="${FLINTVM_INSTALL_FROM:-}"
ALLOW_UNVERIFIED="${FLINTVM_ALLOW_UNVERIFIED:-0}"
NO_PATH="${FLINTVM_NO_MODIFY_PATH:-0}"
RELEASE_BASE="${FLINTVM_RELEASE_BASE:-}"
DIST_URL="${FLINTVM_DIST_URL-https://flint.hatchway.run/dist}"
[ "$DIST_URL" = "github" ] && DIST_URL=""

usage() {
  sed -n '2,/^set -eu$/{ /^set -eu$/!p; }' "$0" | sed 's/^# \{0,1\}//'
  cat <<'EOF'

Options (in addition to the environment above):
  --version VERSION    same as FLINTVM_VERSION
  --prefix DIR         same as FLINTVM_PREFIX
  --from PATH|URL      same as FLINTVM_INSTALL_FROM
  --repo OWNER/NAME    same as FLINTVM_REPO
  --no-modify-path     leave shell startup files alone
  -h, --help           this help
EOF
}

die() {
  printf 'flintvm install: %s\n' "$*" >&2
  exit 1
}

warn() {
  printf 'flintvm install: %s\n' "$*" >&2
}

note() {
  printf '==> %s\n' "$*"
}

while [ $# -gt 0 ]; do
  case "$1" in
    --no-modify-path) NO_PATH=1; shift ;;
    --version) VERSION="${2:?--version needs a value}"; shift 2 ;;
    --version=*) VERSION="${1#*=}"; shift ;;
    --prefix) PREFIX="${2:?--prefix needs a directory}"; shift 2 ;;
    --prefix=*) PREFIX="${1#*=}"; shift ;;
    --from) FROM="${2:?--from needs a path or URL}"; shift 2 ;;
    --from=*) FROM="${1#*=}"; shift ;;
    --repo) REPO="${2:?--repo needs OWNER/NAME}"; shift 2 ;;
    --repo=*) REPO="${1#*=}"; shift ;;
    -h|--help) usage; exit 0 ;;
    *) die "unknown argument: $1 (try --help)" ;;
  esac
done

# shellcheck disable=SC2088  # matching a literal ~ on purpose
case "$PREFIX" in
  "~") PREFIX="$HOME" ;;
  "~/"*) PREFIX="$HOME/${PREFIX#\~/}" ;;
esac
# ~/.flint is where flint 0.1 lived; it becomes a compatibility stub.
if [ "$PREFIX" = "$HOME/.flint" ] || [ "$PREFIX" = "$HOME/.flint/" ]; then
  # shellcheck disable=SC2088  # literal ~ in a message
  warn "~/.flint is the flint 0.1 location; installing into ~/.flintvm instead"
  PREFIX="$HOME/.flintvm"
fi

# --- host checks -----------------------------------------------------------

[ "$(uname -s)" = Darwin ] || die "flintvm runs Linux microVMs on macOS; this is $(uname -s).
       Install it on an Apple silicon Mac (macOS 15 or newer)."

ARCH="$(uname -m)"
if [ "$ARCH" != arm64 ]; then
  if [ "$(sysctl -n sysctl.proc_translated 2>/dev/null || echo 0)" = 1 ]; then
    die "this shell is running under Rosetta (x86_64). Open a native arm64 terminal:
       arch -arm64 /bin/zsh
       and run the installer again."
  fi
  die "flintvm needs Apple silicon (arm64); this Mac reports $ARCH."
fi

MACOS="$(sw_vers -productVersion)"
MACOS_MAJOR="${MACOS%%.*}"
[ "$MACOS_MAJOR" -ge 15 ] || die "macOS $MACOS is too old. flintvm needs macOS 15 or newer
       (it uses the in-kernel GIC API added in macOS 15)."

command -v curl >/dev/null || die "curl is required to download flintvm"
command -v tar >/dev/null || die "tar is required to unpack flintvm"
command -v shasum >/dev/null || die "shasum is required to verify the download"

# --- resolve version -------------------------------------------------------

if [ -z "$FROM" ] && [ -z "$VERSION" ] && [ -n "$DIST_URL" ] && [ -z "$RELEASE_BASE" ]; then
  note "finding the latest flintvm release"
  VERSION="$(curl -fsSL --proto '=https' --tlsv1.2 --retry 3 --connect-timeout 15 "$DIST_URL/latest" 2>/dev/null | tr -d '[:space:]')" || \
    die "cannot reach $DIST_URL/latest
       Check your network, or pass --version X.Y.Z."
  [ -n "$VERSION" ] || die "could not read the latest version from $DIST_URL/latest"
fi
if [ -z "$FROM" ] && [ -z "$VERSION" ]; then
  note "finding the latest flintvm release"
  API="https://api.github.com/repos/$REPO/releases/latest"
  JSON="$(curl -fsSL --proto '=https' --tlsv1.2 --retry 3 --connect-timeout 15 "$API" 2>/dev/null)" || \
    die "cannot reach $API
       Check your network, or pass --version X.Y.Z."
  VERSION="$(printf '%s\n' "$JSON" | sed -n 's/.*"tag_name"[[:space:]]*:[[:space:]]*"v\{0,1\}\([^"]*\)".*/\1/p' | head -1)"
  [ -n "$VERSION" ] || die "could not read the latest version from $API
       Pass --version X.Y.Z explicitly."
fi
VERSION="${VERSION#v}"

if [ -n "$VERSION" ]; then
  NAME="flintvm-$VERSION-darwin-arm64"
else
  NAME=""
fi

# --- download --------------------------------------------------------------

TMP="$(mktemp -d "${TMPDIR:-/tmp}/flintvm-install.XXXXXX")"
cleanup() { rm -rf "$TMP"; }
trap cleanup EXIT HUP INT TERM

TARBALL=""
SHA_FILE=""
case "$FROM" in
  "")
    if [ -n "$RELEASE_BASE" ]; then
      BASE="$RELEASE_BASE"
    elif [ -n "$DIST_URL" ]; then
      BASE="$DIST_URL/v$VERSION"
    else
      BASE="https://github.com/$REPO/releases/download/v$VERSION"
    fi
    URL="$BASE/$NAME.tar.gz"
    note "downloading $NAME.tar.gz"
    TARBALL="$TMP/$NAME.tar.gz"
    curl -fL --proto '=https' --tlsv1.2 --retry 3 --connect-timeout 15 \
      --progress-bar -o "$TARBALL" "$URL" || die "download failed: $URL
       Does release v$VERSION exist? Check ${DIST_URL:-https://github.com/$REPO/releases}"
    SHA_FILE="$TMP/$NAME.tar.gz.sha256"
    curl -fL --proto '=https' --tlsv1.2 --retry 3 --connect-timeout 15 \
      -o "$SHA_FILE" "$URL.sha256" 2>/dev/null || SHA_FILE=""
    ;;
  http://*|https://*)
    note "downloading $FROM"
    BASE="$(dirname "$FROM")"
    FILE="$(basename "$FROM")"
    TARBALL="$TMP/$FILE"
    curl -fL --proto '=https' --tlsv1.2 --retry 3 --connect-timeout 15 \
      --progress-bar -o "$TARBALL" "$FROM" || die "download failed: $FROM"
    SHA_FILE="$TMP/$FILE.sha256"
    curl -fsSL --proto '=https' --tlsv1.2 --retry 3 --connect-timeout 15 \
      -o "$SHA_FILE" "$FROM.sha256" 2>/dev/null || SHA_FILE=""
    ;;
  *)
    [ -f "$FROM" ] || die "no such file: $FROM"
    BASE="$(cd "$(dirname "$FROM")" && pwd)"
    FILE="$(basename "$FROM")"
    TARBALL="$FROM"
    if [ -f "$FROM.sha256" ]; then
      SHA_FILE="$FROM.sha256"
    fi
    if [ -z "$VERSION" ]; then
      case "$FILE" in
        flintvm-*-darwin-arm64.tar.gz)
          VERSION="${FILE#flintvm-}"
          VERSION="${VERSION%-darwin-arm64.tar.gz}"
          NAME="flintvm-$VERSION-darwin-arm64"
          ;;
      esac
    fi
    ;;
esac

[ -f "$TARBALL" ] || die "no tarball to install"

# --- verify ----------------------------------------------------------------

if [ -z "$SHA_FILE" ]; then
  if [ "$ALLOW_UNVERIFIED" = 1 ]; then
    warn "no .sha256 next to $(basename "$TARBALL"); skipping verification (FLINTVM_ALLOW_UNVERIFIED=1)"
  else
    die "no checksum file for $(basename "$TARBALL")
       Expected $(basename "$TARBALL").sha256 beside it. Refusing to install an
       unverified binary; set FLINTVM_ALLOW_UNVERIFIED=1 to override."
  fi
else
  WANT="$(awk 'NR==1 {print $1}' "$SHA_FILE")"
  GOT="$(shasum -a 256 "$TARBALL" | awk '{print $1}')"
  [ -n "$WANT" ] || die "checksum file is empty: $SHA_FILE"
  if [ "$WANT" != "$GOT" ]; then
    die "checksum mismatch for $(basename "$TARBALL")
       expected $WANT
       got      $GOT
       The download is corrupt or was tampered with. Nothing was installed."
  fi
  note "sha256 verified"
fi

# --- unpack ----------------------------------------------------------------

note "unpacking"
mkdir -p "$TMP/unpack"
tar -xzf "$TARBALL" -C "$TMP/unpack" || die "cannot unpack $(basename "$TARBALL")"
SRC=""
for d in "$TMP/unpack"/*; do
  [ -d "$d" ] || continue
  case "$(basename "$d")" in
    flintvm-*-darwin-arm64) SRC="$d"; break ;;
  esac
done
if [ -z "$SRC" ]; then
  # FLINTVM_INSTALL_FROM may point at a tarball with a different directory name.
  for d in "$TMP/unpack"/*; do
    [ -d "$d" ] && { SRC="$d"; break; }
  done
fi
[ -n "$SRC" ] || die "the tarball has no top-level directory"
if [ ! -e "$SRC/bin/flintvm" ] && [ -f "$SRC/share/flint/vmlinux" ]; then
  die "$(basename "$SRC") is a flint 0.1 tarball; this installer installs flintvm 0.2 or newer.
       Install 0.1 releases with the installer that shipped with them."
fi
for f in bin/flintvm bin/flintvmd bin/flintvm-vmm share/flintvm/vmlinux share/flintvm/flint-agent; do
  [ -f "$SRC/$f" ] || die "the tarball is incomplete: missing $f"
done
BIN_DESC="$(file -b "$SRC/bin/flintvm" 2>/dev/null || true)"
case "$BIN_DESC" in
  *arm64*) ;;
  "") ;;
  *) die "this tarball is not for Apple silicon: $(basename "$SRC") ($BIN_DESC)" ;;
esac

# --- install ---------------------------------------------------------------

BIN_DIR="$PREFIX/bin"
SHARE_DIR="$PREFIX/share/flintvm"
DOC_DIR="$PREFIX/share/doc/flintvm"

mkdir -p "$BIN_DIR" "$SHARE_DIR" 2>/dev/null || die "cannot create $BIN_DIR
       Pick a writable prefix: --prefix \"\$HOME/.flintvm\" (default) or set FLINTVM_PREFIX.
       flintvm installs without sudo."
[ -w "$BIN_DIR" ] || die "$BIN_DIR is not writable.
       Pick a writable prefix with --prefix, or fix ownership of $PREFIX.
       flintvm never needs sudo."

note "installing into $PREFIX"
for bin in flintvm flintvmd flintvm-vmm; do
  install -m 0755 "$SRC/bin/$bin" "$BIN_DIR/$bin"
done
# 0.1 names, until 0.4.0: a `flint` shim that prints a note and runs flintvm,
# and flintd / flint-vmm symlinks so existing integrations keep working.
if [ -f "$SRC/bin/flint" ]; then
  rm -f "$BIN_DIR/flint"
  install -m 0755 "$SRC/bin/flint" "$BIN_DIR/flint"
fi
ln -sf flintvmd "$BIN_DIR/flintd"
ln -sf flintvm-vmm "$BIN_DIR/flint-vmm"
install -m 0644 "$SRC/share/flintvm/vmlinux" "$SHARE_DIR/vmlinux"
install -m 0755 "$SRC/share/flintvm/flint-agent" "$SHARE_DIR/flint-agent"
# Extra runtime data shipped beside the binaries (bundled agent Flintfile,
# net policy presets, ...).
for extra in "$SRC"/share/flintvm/*; do
  [ -f "$extra" ] || continue
  case "$(basename "$extra")" in
    vmlinux|flint-agent) continue ;;
    mke2fs|debugfs)
      install -m 0755 "$extra" "$SHARE_DIR/$(basename "$extra")"
      xattr -d com.apple.quarantine "$SHARE_DIR/$(basename "$extra")" 2>/dev/null || true
      continue ;;
  esac
  install -m 0644 "$extra" "$SHARE_DIR/$(basename "$extra")"
done
for doc in LICENSE NOTICE THIRD_PARTY.md README.md; do
  if [ -f "$SRC/$doc" ]; then
    mkdir -p "$DOC_DIR"
    install -m 0644 "$SRC/$doc" "$DOC_DIR/$doc"
  fi
done
if [ -d "$SRC/third_party" ]; then
  mkdir -p "$DOC_DIR"
  rm -rf "$DOC_DIR/third_party"
  cp -R "$SRC/third_party" "$DOC_DIR/third_party"
fi

# --- signature -------------------------------------------------------------

VMM="$BIN_DIR/flintvm-vmm"
# Files extracted from a browser-downloaded tarball carry the quarantine bit.
xattr -d com.apple.quarantine "$BIN_DIR/flintvm" "$BIN_DIR/flintvmd" "$BIN_DIR/flint" "$VMM" 2>/dev/null || true

has_entitlement() {
  codesign -d --entitlements - "$1" 2>/dev/null | grep -q com.apple.security.hypervisor
}

if ! codesign --verify --strict "$VMM" 2>/dev/null || ! has_entitlement "$VMM"; then
  note "re-applying the ad-hoc hypervisor signature to flintvm-vmm"
  ENT="$TMP/flint.entitlements"
  cat > "$ENT" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>com.apple.security.hypervisor</key>
    <true/>
</dict>
</plist>
PLIST
  codesign -s - -f --entitlements "$ENT" "$VMM" || die "codesign failed on $VMM"
fi
codesign --verify --strict "$VMM" || die "flintvm-vmm's signature does not verify"
has_entitlement "$VMM" || die "flintvm-vmm is missing com.apple.security.hypervisor;
       flintvm cannot start VMs. Report this at https://github.com/$REPO/issues"

# --- flint 0.1 -> flintvm --------------------------------------------------

# Move a flint 0.1 store (~/.flint) to ~/.flintvm. flintvm does this on first
# use too; doing it here gives the user the result (or what blocks it) now.
MIGRATED=0
if [ -d "$HOME/.flint" ] && [ ! -e "$HOME/.flint/MOVED_TO_FLINTVM" ]; then
  note "moving your flint 0.1 data from ~/.flint to ~/.flintvm"
  if "$BIN_DIR/flintvm" migrate; then
    MIGRATED=1
  else
    warn "your data stays in ~/.flint for now; it moves on the next flintvm command"
  fi
fi

# PATH lines an older installer added for ~/.flint/bin: point them at the new
# bin directory in place (never add a second line).
# shellcheck disable=SC2016  # Expand HOME and PATH in the user's shell.
OLD_SH_LINE='case ":$PATH:" in *":$HOME/.flint/bin:"*) ;; *) export PATH="$HOME/.flint/bin:$PATH" ;; esac'
# shellcheck disable=SC2016
NEW_SH_LINE='case ":$PATH:" in *":$HOME/.flintvm/bin:"*) ;; *) export PATH="$HOME/.flintvm/bin:$PATH" ;; esac'
# shellcheck disable=SC2016
OLD_FISH_LINE='fish_add_path --path "$HOME/.flint/bin"'
# shellcheck disable=SC2016
NEW_FISH_LINE='fish_add_path --path "$HOME/.flintvm/bin"'

# rewrite_rc FILE OLD NEW: replace OLD lines (and their "# flint" comment)
# with NEW; if NEW is already there, drop OLD instead.
rewrite_rc() {
  [ -f "$1" ] || return 1
  grep -Fqx "$2" "$1" 2>/dev/null || return 1
  _drop=0
  grep -Fqx "$3" "$1" 2>/dev/null && _drop=1
  OLD="$2" NEW="$3" DROP="$_drop" awk '
    { line[NR] = $0 }
    END {
      old = ENVIRON["OLD"]; new = ENVIRON["NEW"]; drop = ENVIRON["DROP"] == "1"
      for (i = 1; i <= NR; i++) {
        l = line[i]
        if (l == "# flint" && line[i + 1] == old) {
          if (drop) continue
          l = "# flintvm"
        } else if (l == old) {
          if (drop) continue
          l = new
        }
        print l
      }
    }' "$1" > "$TMP/rc" || return 1
  # Write through (keeps the file's mode, owner and any symlink).
  cat "$TMP/rc" > "$1"
}

if [ "$PREFIX" = "$HOME/.flintvm" ] && [ "$NO_PATH" != 1 ]; then
  for rc in "${ZDOTDIR:-$HOME}/.zshrc" "$HOME/.bash_profile" "$HOME/.bash_login" \
            "$HOME/.profile" "$HOME/.bashrc"; do
    if rewrite_rc "$rc" "$OLD_SH_LINE" "$NEW_SH_LINE"; then
      note "updated the flint PATH line in $rc to ~/.flintvm/bin"
    fi
  done
  FISH_RC="${XDG_CONFIG_HOME:-$HOME/.config}/fish/config.fish"
  if rewrite_rc "$FISH_RC" "$OLD_FISH_LINE" "$NEW_FISH_LINE"; then
    note "updated the flint PATH line in $FISH_RC to ~/.flintvm/bin"
  fi
fi

# --- next steps ------------------------------------------------------------

NEED_PATH=0
case ":$PATH:" in
  *":$BIN_DIR:"*) ;;
  *) NEED_PATH=1 ;;
esac

echo
DISPLAY_PREFIX="$PREFIX"
# shellcheck disable=SC2088  # matching a literal ~ on purpose
case "$PREFIX" in
  "$HOME") DISPLAY_PREFIX="~" ;;
  "$HOME"/*) DISPLAY_PREFIX="~/${PREFIX#"$HOME"/}" ;;
esac
echo "flintvm ${VERSION:-unknown} installed in $DISPLAY_PREFIX"
if [ "$MIGRATED" = 1 ] || [ -d "$HOME/.flint" ]; then
  echo "flint is now flintvm: use the flintvm command (flint keeps working until 0.4.0)."
fi
NEXT="flintvm doctor"
# shellcheck disable=SC2016  # Expand HOME and PATH in the user's shell.
if [ "$NEED_PATH" = 1 ]; then
  SHELL_NAME="$(basename "${SHELL:-/bin/zsh}")"
  LINE="$NEW_SH_LINE"
  RC=""
  case "$SHELL_NAME" in
    zsh) RC="${ZDOTDIR:-$HOME}/.zshrc" ;;
    bash)
      RC="$HOME/.bash_profile"
      for profile in .bash_profile .bash_login .profile; do
        if [ -f "$HOME/$profile" ]; then RC="$HOME/$profile"; break; fi
      done ;;
    fish)
      RC="${XDG_CONFIG_HOME:-$HOME/.config}/fish/config.fish"
      LINE="$NEW_FISH_LINE" ;;
  esac
  if [ "$PREFIX" = "$HOME/.flintvm" ] && [ "$NO_PATH" != 1 ] && [ -n "$RC" ]; then
    if ! grep -Fqx "$LINE" "$RC" 2>/dev/null; then
      note "Adding ~/.flintvm/bin to PATH in $RC for new terminals (--no-modify-path to skip)"
      if ! mkdir -p "$(dirname "$RC")" || ! printf '\n# flintvm\n%s\n' "$LINE" >> "$RC"; then
        warn "could not update $RC; add $BIN_DIR to PATH manually"
      fi
    fi
  else
    note "Shell files unchanged. Add $BIN_DIR to PATH for future terminals."
  fi
  if [ "$PREFIX" = "$HOME/.flintvm" ]; then
    NEXT='export PATH="$HOME/.flintvm/bin:$PATH" && flintvm doctor'
    if [ "$SHELL_NAME" = fish ]; then NEXT='fish_add_path --path "$HOME/.flintvm/bin"; and flintvm doctor'; fi
  else
    NEXT="'$(printf '%s' "$BIN_DIR" | sed "s/'/'\\\\''/g")/flintvm' doctor"
  fi
fi
# --- running services ---------------------------------------------------

# Processes started from the previous flintvm keep running it until they
# restart. Plugin services (LaunchAgents) are restarted onto this one now;
# flintvmd only when you say so (its VMs keep running across a restart).
NEW_VERSION="$("$BIN_DIR/flintvm" --version 2>/dev/null | awk '{print $2}')"
DATA_DIR="${FLINTVM_DATA_DIR:-$HOME/.flintvm}"
if ls "$DATA_DIR"/plugins/*/receipt.json >/dev/null 2>&1; then
  note "restarting plugin services that still run the previous flintvm"
  "$BIN_DIR/flintvm" plugin restart --stale ||
    warn "some plugin services did not restart; run: flintvm plugin restart --stale"
fi
RUNNING="$("$BIN_DIR/flintvm" --json daemon status 2>/dev/null | sed -n 's/^ *"version": *"\([^"]*\)".*/\1/p' | head -1)"
if [ -n "$RUNNING" ] && [ -n "$NEW_VERSION" ] && [ "$RUNNING" != "$NEW_VERSION" ]; then
  note "flintvmd $RUNNING is still running. Switch it to $NEW_VERSION (VMs keep running):"
  printf '  flintvm daemon restart\n'
fi

printf '\nNext (in this terminal):\n  %s\n' "$NEXT"
printf 'Docs: https://flint.hatchway.run/\n'
