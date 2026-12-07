#!/bin/sh
# Package a built gqlcli binary for a GitHub Release asset.
#
# Usage: package-release.sh <version> <target> <binary-path>
# Writes gqlcli-<version>-<target>.tar.gz (or .zip on Windows) and a sibling
# .sha256 file into the current directory. The archive contains the binary,
# README.md and LICENSE in a versioned directory.
set -eu

if [ "$#" -ne 3 ]; then
  printf 'usage: %s <version> <target> <binary-path>\n' "$0" >&2
  exit 2
fi

VERSION=$1
TARGET=$2
BIN=$3

if [ ! -f "$BIN" ]; then
  printf 'error: binary not found: %s\n' "$BIN" >&2
  exit 1
fi

NAME="gqlcli-${VERSION}-${TARGET}"
OUT=$(pwd)

ROOT=$(CDPATH='' cd -- "$(dirname -- "$0")/.." && pwd)
if [ ! -f "$ROOT/README.md" ] || [ ! -f "$ROOT/LICENSE" ]; then
  printf 'error: README.md or LICENSE missing in %s\n' "$ROOT" >&2
  exit 1
fi

STAGE=$(mktemp -d "${TMPDIR:-/tmp}/gqlcli-pkg.XXXXXX")
trap 'rm -rf "$STAGE"' EXIT
mkdir -p "$STAGE/$NAME"

case "$TARGET" in
  *windows*) DEST="$STAGE/$NAME/gqlcli.exe" ;;
  *)         DEST="$STAGE/$NAME/gqlcli" ;;
esac
cp "$BIN" "$DEST"
chmod +x "$DEST" 2>/dev/null || true
cp "$ROOT/README.md" "$ROOT/LICENSE" "$STAGE/$NAME/"

case "$TARGET" in
  *windows*)
    ARCHIVE="${NAME}.zip"
    if command -v zip >/dev/null 2>&1; then
      (cd "$STAGE" && zip -r "$OUT/$ARCHIVE" "$NAME")
    else
      PYTHON=python3
      command -v python3 >/dev/null 2>&1 || PYTHON=python
      "$PYTHON" - "$STAGE" "$NAME" "$OUT/$ARCHIVE" <<'PY'
import os, sys, zipfile
root, name, dest = sys.argv[1], sys.argv[2], sys.argv[3]
base = os.path.join(root, name)
with zipfile.ZipFile(dest, "w", zipfile.ZIP_DEFLATED) as zf:
    for dirpath, _, files in os.walk(base):
        for fn in files:
            path = os.path.join(dirpath, fn)
            zf.write(path, os.path.relpath(path, root))
PY
    fi
    ;;
  *)
    ARCHIVE="${NAME}.tar.gz"
    tar -C "$STAGE" -czf "$OUT/$ARCHIVE" "$NAME"
    ;;
esac

if command -v sha256sum >/dev/null 2>&1; then
  sha256sum "$ARCHIVE" > "$ARCHIVE.sha256"
else
  shasum -a 256 "$ARCHIVE" > "$ARCHIVE.sha256"
fi

printf 'wrote %s and %s.sha256\n' "$ARCHIVE" "$ARCHIVE"
