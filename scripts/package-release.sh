#!/bin/sh
set -eu
umask 022

[ "$#" -eq 4 ] || {
  echo "usage: $0 BINARY TARGET VERSION OUTPUT_DIR" >&2
  exit 2
}
BINARY=$1
TARGET=$2
VERSION=$3
OUTPUT_DIR=$4
NAME="qb-manager-$VERSION-$TARGET"
SOURCE_DATE_EPOCH=${SOURCE_DATE_EPOCH:-0}

[ -x "$BINARY" ] || { echo "release binary is not executable: $BINARY" >&2; exit 1; }
case "$VERSION" in *[!0-9A-Za-z.-]*|'') echo "unsafe version" >&2; exit 1 ;; esac
case "$TARGET" in *[!0-9A-Za-z_-]*|'') echo "unsafe target" >&2; exit 1 ;; esac

WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT HUP INT TERM
ROOT="$WORK/$NAME"
mkdir -p "$ROOT" "$OUTPUT_DIR"
install -m 0755 "$BINARY" "$ROOT/qb-manager"
for path in LICENSE README.md README.zh-CN.md config.example.yaml libraries.example.yaml; do
  install -m 0644 "$path" "$ROOT/$path"
done
cp -R docs deploy scripts "$ROOT/"
find "$ROOT" -type d -exec chmod 0755 {} \;
find "$ROOT" -type f -name '*.sh' -exec chmod 0755 {} \;
find "$ROOT" -type f ! -name '*.sh' ! -name qb-manager -exec chmod 0644 {} \;
find "$ROOT" -exec touch -d "@$SOURCE_DATE_EPOCH" {} \;

ARCHIVE="$OUTPUT_DIR/$NAME.tar.gz"
tar --sort=name --mtime="@$SOURCE_DATE_EPOCH" --owner=0 --group=0 --numeric-owner \
  -C "$WORK" -cf - "$NAME" | gzip -n >"$ARCHIVE"
(cd "$OUTPUT_DIR" && sha256sum "$NAME.tar.gz" >"$NAME.tar.gz.sha256")
echo "$ARCHIVE"
