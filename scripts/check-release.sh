#!/bin/sh
set -eu

VERSION=$(sed -n 's/^version = "\([^"]*\)"/\1/p' Cargo.toml | sed -n '1p')
[ -n "$VERSION" ] || { echo "Cargo.toml package version not found" >&2; exit 1; }
LOCK_VERSION=$(awk '
  $0 == "name = \"qb-manager\"" { package=1; next }
  package && /^version = / { sub(/^version = "/, ""); sub(/"$/, ""); print; exit }
' Cargo.lock)
[ "$VERSION" = "$LOCK_VERSION" ] || {
  echo "Cargo.toml ($VERSION) and Cargo.lock ($LOCK_VERSION) disagree" >&2
  exit 1
}

EXPECTED=${1:-$VERSION}
EXPECTED=${EXPECTED#v}
[ "$VERSION" = "$EXPECTED" ] || {
  echo "tag/expected version $EXPECTED does not match Cargo.toml $VERSION" >&2
  exit 1
}
grep -F "## [$VERSION]" CHANGELOG.md >/dev/null || {
  echo "CHANGELOG.md has no $VERSION heading" >&2
  exit 1
}

if [ -x target/release/qb-manager ]; then
  FIRST_LINE=$(target/release/qb-manager --version | sed -n '1p')
  [ "$FIRST_LINE" = "qb-manager $VERSION" ] || {
    echo "CLI version mismatch: $FIRST_LINE" >&2
    exit 1
  }
fi

if git rev-parse --git-dir >/dev/null 2>&1; then
  EXPECTED_COMMIT=$(git rev-parse --short=12 HEAD)
  if [ -x target/release/qb-manager ]; then
    target/release/qb-manager --version | grep -F "commit $EXPECTED_COMMIT" >/dev/null || {
      echo "CLI commit metadata does not match HEAD" >&2
      exit 1
    }
  fi
fi

echo "release metadata ok: $VERSION"
