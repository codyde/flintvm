#!/bin/bash
# Stamp a release version everywhere it is reported.
#
#   scripts/set-version.sh 0.3.11
#   scripts/set-version.sh 0.3.11 --sha256 <tarball-sha256>
#
# The current version is read from [workspace.package] version in Cargo.toml.
# The script rewrites every tracked text file that mentions it: workspace and
# standalone Cargo.toml versions, Cargo.lock entries for local packages,
# AGENT_VERSION and test/e2e fixtures, the Homebrew formula URL/tarball name
# (and sha256 when --sha256 is given), install.sh / release.sh examples,
# README and docs (including docs/PROTOCOL.md examples), and the top release
# section + link of CHANGELOG.md. Historical CHANGELOG sections are untouched,
# and so is any line containing `set-version: keep` (a version that is a fact
# about the past or a fixed floor, not "the current version").
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

NEW="${1:-}"
[ -n "$NEW" ] || { echo "usage: scripts/set-version.sh <version> [--sha256 <hex>]" >&2; exit 2; }
shift
NEW="${NEW#v}"
SHA=""
while [ $# -gt 0 ]; do
  case "$1" in
    --sha256) SHA="${2:?--sha256 needs a hex digest}"; shift 2 ;;
    --sha256=*) SHA="${1#*=}"; shift ;;
    -h|--help) sed -n '2,13p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
    *) echo "set-version: unknown argument: $1" >&2; exit 2 ;;
  esac
done

case "$NEW" in
  *[!0-9A-Za-z.+-]*|"") echo "set-version: invalid version: $NEW" >&2; exit 2 ;;
esac
if [ -n "$SHA" ]; then
  case "$SHA" in
    *[!0-9a-f]*|"") echo "set-version: --sha256 must be lowercase hex" >&2; exit 2 ;;
  esac
fi

OLD="$(sed -n '/^\[workspace.package\]/,/^\[/s/^version *= *"\([^"]*\)".*/\1/p' Cargo.toml | head -1)"
[ -n "$OLD" ] || { echo "set-version: cannot read workspace version from Cargo.toml" >&2; exit 1; }

echo "set-version: $OLD -> $NEW"

python3 - "$OLD" "$NEW" "$SHA" <<'PY'
import os, re, subprocess, sys
old, new, sha = sys.argv[1], sys.argv[2], sys.argv[3]

if old == new:
    if sha and os.path.exists("packaging/homebrew/flintvm.rb"):
        t = open("packaging/homebrew/flintvm.rb").read()
        t2 = re.sub(r'(?m)^(  sha256 ")[0-9a-f]*(")', r'\g<1>' + sha + r'\g<2>', t)
        if t2 != t:
            open("packaging/homebrew/flintvm.rb", "w").write(t2)
            print("  updated packaging/homebrew/flintvm.rb")
    sys.exit(0)

def tracked():
    out = subprocess.run(["git", "ls-files", "-z"], capture_output=True, check=True).stdout
    return [p.decode() for p in out.split(b"\0") if p]

# Refuse to collide with an older CHANGELOG heading.
if os.path.exists("CHANGELOG.md"):
    cl = open("CHANGELOG.md").read()
    heads = re.findall(r"^## \[([^\]]+)\]", cl, re.M)
    top = heads[0] if heads else None
    if new in heads and old in heads and new != old and top != new:
        sys.exit(f"set-version: CHANGELOG already has a [{new}] heading (old is {old})")

# Third-party packages that happen to share the old version number.
same_version_deps = set()
if os.path.exists("Cargo.lock"):
    for name, v in re.findall(r'(?m)^name = "([^"]+)"\nversion = "([^"]+)"', open("Cargo.lock").read()):
        if v == old and not name.startswith("flint"):
            same_version_deps.add(name)

changed = []
def write(path, text):
    open(path, "w").write(text)
    changed.append(path)

for path in tracked():
    if not os.path.isfile(path):
        continue
    # Data snapshots that may contain unrelated crate/image version numbers.
    if path.startswith(("third_party/", "bench/results/", "feed/", "site/", "docs/design/")):
        continue
    try:
        text = open(path, encoding="utf-8").read()
    except (UnicodeDecodeError, IsADirectoryError):
        continue  # binary
    if old not in text:
        continue
    if path == "CHANGELOG.md":
        # Only the current (top) section and its link line; history stays put.
        m = re.search(r"^## \[", text, re.M)
        if m:
            nxt = re.search(r"^## \[", text[m.end():], re.M)
            end = m.end() + nxt.start() if nxt else len(text)
            top = text[m.start():end].replace(old, new)
            link_new = f"[{new}]: https://github.com/codyde/flintvm/releases/tag/v{new}"
            rest = text[end:]
            old_link = re.compile(r"(?m)^\[" + re.escape(old) + r"\]: .*$")
            if re.search(r"(?m)^\[" + re.escape(new) + r"\]:", rest):
                # The new link is already present (e.g. added with the entry);
                # drop the old release's link line only if the old version is
                # no longer a CHANGELOG heading.
                if f"## [{old}]" not in rest:
                    rest = old_link.sub("", rest).replace("\n\n\n", "\n\n")
            else:
                rest = old_link.sub(link_new, rest)
            # keep the old link as history if that section still exists
            new_text = text[:m.start()] + top + rest
        else:
            new_text = text
        if sha:
            pass
        if new_text != text:
            write(path, new_text)
        continue
    if path == "Cargo.lock" or path.endswith("/Cargo.lock"):
        # Only local packages: `name = "flint*"\nversion = "OLD"`.
        def repl(m):
            return m.group(0).replace(old, new)
        new_text = re.sub(r'(?m)^name = "(?:flint[^"]*)"\nversion = "' + re.escape(old) + r'"', repl, text)
        if new_text != text:
            write(path, new_text)
        continue
    # Whole version numbers only: `0.1.3` must not match inside `10.1.3.3`.
    # Lines naming a third-party crate at the same version (vm-fdt 0.3.0,
    # minisign-verify 0.3.2) are that crate's version, not ours.
    ver = re.compile(r'(?<![\d.])' + re.escape(old) + r'(?![\d])')
    new_text = "".join(
        line if any(n in line for n in same_version_deps) or "set-version: keep" in line
        else ver.sub(new, line)
        for line in text.splitlines(keepends=True))
    if path == "packaging/homebrew/flintvm.rb" and sha:
        new_text = re.sub(r'(?m)^(  sha256 ")[0-9a-f]*(")', r'\g<1>' + sha + r'\g<2>', new_text)
    if new_text != text:
        write(path, new_text)

# The formula sha can be set even when the version string did not change.
if sha and "packaging/homebrew/flintvm.rb" not in changed:
    p = "packaging/homebrew/flintvm.rb"
    if os.path.exists(p):
        t = open(p).read()
        t2 = re.sub(r'(?m)^(  sha256 ")[0-9a-f]*(")', r'\g<1>' + sha + r'\g<2>', t)
        if t2 != t:
            write(p, t2)

for p in sorted(set(changed)):
    print("  updated", p)
if not changed:
    print("  (no files changed)")
PY

echo
echo "Next:"
echo "  cargo check -p flint -p flintd   # refresh hashes if Cargo.lock changed"
echo "  scripts/release.sh --version $NEW --kernel ~/flint/assets/vmlinux-flint"
echo "  scripts/set-version.sh $NEW --sha256 <tarball sha256>   # after the build"
