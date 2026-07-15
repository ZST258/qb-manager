#!/bin/sh
# qB AutoRun on torrent finished. Runs INSIDE container.
# Queues both codec and duplicate checks for host qb-manager.
HASH="$1"
if [ -z "$HASH" ]; then
  echo "usage: on-finished.sh <torrent-hash>" >&2
  exit 1
fi
DIR=$(dirname "$0")
"$DIR/check-format.sh" "$HASH"
"$DIR/check-dup.sh" "$HASH"
exit 0
