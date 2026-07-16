#!/bin/sh
set -eu

echo "check-format.sh is deprecated; forwarding to the durable finished-event hook" >&2
SCRIPT_DIR=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)
exec "$SCRIPT_DIR/on-finished.sh" "${1:-}"
