#!/bin/sh
set -eu

SCRIPT_DIR=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)
command -v python3 >/dev/null 2>&1 || {
  echo "python3 is required for documentation validation" >&2
  exit 1
}
python3 "$SCRIPT_DIR/check_docs.py"
